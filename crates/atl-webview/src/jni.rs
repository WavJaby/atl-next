// SPDX-License-Identifier: AGPL-3.0-or-later
//! The JNI exports: `JNI_OnLoad` and one `Java_*` per native method of the forwarders, each converting at once to safe values and calling safe code.
//! Symbol names are JNI's short form (class + method; no native overloads in these classes). Provider natives run on the WebView's thread (WebView.checkThread: the thread whose Looper is
//! getWebViewLooper(), any Looper thread); the engine runs on the display thread and its events and results arrive there, and are posted to the WebView's Looper ([`view_poster`], display-thread
//! plan D5), so every client callback runs on the WebView's thread; `Statics.getDefaultUserAgent` runs on whatever thread called; bridge calls run on the "JavaBridge" thread ([`bridge_thread`]),
//! which finds their objects itself. No provider native asks the engine for state: the getters read the [`Mirror`] the events keep.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::ThreadId;

use atl_looper::{LooperApi, Poster};

use atl_platform_ui::webview::{
    ClaimReply, InputClaim, LoadError, NavigationRequest, PopupToken, PromptReply, SettingValue,
    WebEngine as _, WebEvent, WebProxy, WebSetting, WebView as _,
};
use atl_platform_ui::{PlatformWebEngine, PlatformWebView};

use crate::bridge;
use popup::{ContentState, Effect, Target};

#[path = "popup.rs"]
mod popup;
use crate::settings::{AppDefaults, Setting, Settings};

mod generated {
    #![allow(non_camel_case_types, non_snake_case, dead_code, clippy::all)]
    include!(concat!(env!("OUT_DIR"), "/jni.rs"));
}
mod window {
    #![allow(non_camel_case_types, non_snake_case, dead_code, clippy::all)]
    include!(concat!(env!("OUT_DIR"), "/window.rs"));
}
use generated::{_jfieldID, _jmethodID, JNIInvokeInterface, JNINativeInterface, jvalue};

type Env = *mut *const JNINativeInterface;
type Vm = *mut *const JNIInvokeInterface;
type Obj = *mut c_void;
type Mid = *mut _jmethodID;

macro_rules! jni_call {
    ($env:expr, $f:ident $(, $arg:expr)* $(,)?) => {{
        let env: Env = $env;
        // SAFETY: a JNIEnv ART gave this thread (native call or attach); its table is ART's for the thread's life.
        let f = unsafe { (**env).$f }.expect(concat!("JNIEnv has no ", stringify!($f)));
        // SAFETY: the function's own contract, met by each caller (live refs, NUL-terminated names, signatures matching the arguments).
        unsafe { f(env $(, $arg)*) }
    }};
}

/// `JNI_VERSION_1_6` (jni.h).
const JNI_VERSION_1_6: i32 = 0x0001_0006;
const NULL: Obj = std::ptr::null_mut();

/// The process's JavaVM (JNI_OnLoad), for threads and callbacks with no JNIEnv in hand.
static VM: OnceLock<usize> = OnceLock::new();

/// Installs this library's tracing subscriber (its own copy of `tracing`: the launcher's is not reachable): stderr, which atld points at the process log, as the launcher's trace.rs does.
#[unsafe(no_mangle)]
pub extern "C" fn JNI_OnLoad(vm: *mut c_void, _reserved: *mut c_void) -> i32 {
    let _ = VM.set(vm as usize);
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false)
        .try_init();
    JNI_VERSION_1_6
}

fn vm() -> Vm {
    *VM.get().expect("JNI_OnLoad ran before any native") as Vm
}

/// The calling thread's JNIEnv; the thread is attached (the UI thread is ART's main thread).
fn env_now() -> Option<Env> {
    let vm = vm();
    let mut env: *mut c_void = NULL;
    // SAFETY: ART's JavaVM, valid for the process; GetEnv writes the env or fails.
    let get = unsafe { (**vm).GetEnv }?;
    // SAFETY: as above.
    (unsafe { get(vm, &mut env, JNI_VERSION_1_6) } == 0).then_some(env.cast())
}

fn pending(env: Env) -> bool {
    jni_call!(env, ExceptionCheck) != 0
}

/// Throws `class(message)`; the native then returns its default and ART raises it.
fn throw(env: Env, class: &CStr, message: &str) {
    let c = jni_call!(env, FindClass, class.as_ptr());
    if c.is_null() {
        return; // FindClass left its NoClassDefFoundError pending
    }
    let m = cstring(message);
    jni_call!(env, ThrowNew, c, m.as_ptr());
}

fn throw_uoe(env: Env, api: &str) {
    throw(
        env,
        c"java/lang/UnsupportedOperationException",
        crate::refuse(api),
    );
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', " ")).unwrap_or_default()
}

fn new_string(env: Env, s: &str) -> Obj {
    let c = cstring(s);
    jni_call!(env, NewStringUTF, c.as_ptr())
}

/// A Java String's contents, None for null.
fn string(env: Env, s: Obj) -> Option<String> {
    if s.is_null() {
        return None;
    }
    let chars = jni_call!(env, GetStringUTFChars, s, std::ptr::null_mut());
    if chars.is_null() {
        return None;
    }
    // SAFETY: GetStringUTFChars returned a NUL-terminated modified-UTF-8 buffer, valid until released below.
    let out = unsafe { CStr::from_ptr(chars) }
        .to_string_lossy()
        .into_owned();
    jni_call!(env, ReleaseStringUTFChars, s, chars);
    Some(out)
}

fn delete_local(env: Env, o: Obj) {
    if !o.is_null() {
        jni_call!(env, DeleteLocalRef, o);
    }
}

/// `obj`'s method `name` `sig`, or null with NoSuchMethodError pending.
fn method(env: Env, obj: Obj, name: &CStr, sig: &CStr) -> Mid {
    let c = jni_call!(env, GetObjectClass, obj);
    let m = jni_call!(env, GetMethodID, c, name.as_ptr(), sig.as_ptr());
    delete_local(env, c);
    m
}

/// The WebViewClient.ERROR_* (WebViewClient.java) of a failed load.
fn error_code(kind: LoadError) -> i32 {
    match kind {
        LoadError::HostLookup => -2,                   // ERROR_HOST_LOOKUP
        LoadError::Network => -6,                      // ERROR_CONNECT
        LoadError::Timeout => -8,                      // ERROR_TIMEOUT
        LoadError::UnsupportedScheme => -10,           // ERROR_UNSUPPORTED_SCHEME
        LoadError::NotFound => -14,                    // ERROR_FILE_NOT_FOUND
        LoadError::Cancelled | LoadError::Other => -1, // ERROR_UNKNOWN
    }
}

fn call_void(env: Env, obj: Obj, name: &CStr, sig: &CStr, args: &[jvalue]) {
    let m = method(env, obj, name, sig);
    if !m.is_null() {
        jni_call!(env, CallVoidMethodA, obj, m, args.as_ptr());
    }
}

fn call_obj(env: Env, obj: Obj, name: &CStr, sig: &CStr, args: &[jvalue]) -> Obj {
    let m = method(env, obj, name, sig);
    if m.is_null() {
        return NULL;
    }
    jni_call!(env, CallObjectMethodA, obj, m, args.as_ptr())
}

fn call_bool(env: Env, obj: Obj, name: &CStr, sig: &CStr, args: &[jvalue]) -> bool {
    let m = method(env, obj, name, sig);
    !m.is_null() && jni_call!(env, CallBooleanMethodA, obj, m, args.as_ptr()) != 0
}

fn call_int(env: Env, obj: Obj, name: &CStr, sig: &CStr, args: &[jvalue]) -> i32 {
    let m = method(env, obj, name, sig);
    if m.is_null() {
        return 0;
    }
    jni_call!(env, CallIntMethodA, obj, m, args.as_ptr())
}

fn call_long(env: Env, obj: Obj, name: &CStr, sig: &CStr) -> i64 {
    let m = method(env, obj, name, sig);
    if m.is_null() {
        return 0;
    }
    jni_call!(env, CallLongMethodA, obj, m, std::ptr::null())
}

fn call_float(env: Env, obj: Obj, name: &CStr, sig: &CStr) -> f32 {
    let m = method(env, obj, name, sig);
    if m.is_null() {
        return 0.0;
    }
    jni_call!(env, CallFloatMethodA, obj, m, std::ptr::null())
}

fn field(env: Env, obj: Obj, name: &CStr, sig: &CStr) -> *mut _jfieldID {
    let c = jni_call!(env, GetObjectClass, obj);
    let f = jni_call!(env, GetFieldID, c, name.as_ptr(), sig.as_ptr());
    delete_local(env, c);
    f
}

fn object_field(env: Env, obj: Obj, name: &CStr, sig: &CStr) -> Obj {
    let f = field(env, obj, name, sig);
    if f.is_null() {
        NULL
    } else {
        jni_call!(env, GetObjectField, obj, f)
    }
}

fn l(o: Obj) -> jvalue {
    jvalue { l: o }
}

/// A static String field of `class`, or None (with an exception pending).
fn static_string(env: Env, class: &CStr, name: &CStr) -> Option<String> {
    let c = jni_call!(env, FindClass, class.as_ptr());
    if c.is_null() {
        return None;
    }
    let id = jni_call!(
        env,
        GetStaticFieldID,
        c,
        name.as_ptr(),
        c"Ljava/lang/String;".as_ptr()
    );
    if id.is_null() {
        return None;
    }
    let s = jni_call!(env, GetStaticObjectField, c, id);
    if pending(env) {
        return None;
    }
    string(env, s)
}

/// An exception a callback left pending where no Java frame catches it (an engine event on the GLib loop): handed to the thread's uncaught-exception handler, as ART does for one escaping a Looper callback.
fn raise_uncaught(env: Env) {
    let t = jni_call!(env, ExceptionOccurred);
    if t.is_null() {
        return;
    }
    jni_call!(env, ExceptionClear);
    let thread_class = jni_call!(env, FindClass, c"java/lang/Thread".as_ptr());
    let current = jni_call!(
        env,
        GetStaticMethodID,
        thread_class,
        c"currentThread".as_ptr(),
        c"()Ljava/lang/Thread;".as_ptr()
    );
    let thread = jni_call!(
        env,
        CallStaticObjectMethodA,
        thread_class,
        current,
        std::ptr::null()
    );
    let handler = call_obj(
        env,
        thread,
        c"getUncaughtExceptionHandler",
        c"()Ljava/lang/Thread$UncaughtExceptionHandler;",
        &[],
    );
    if !handler.is_null() {
        call_void(
            env,
            handler,
            c"uncaughtException",
            c"(Ljava/lang/Thread;Ljava/lang/Throwable;)V",
            &[l(thread), l(t)],
        );
    }
}

// ---- Statics, refusals ----

/// The one Statics instance (a global ref, kept for the process).
static STATICS: OnceLock<usize> = OnceLock::new();

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_WebViewChromiumFactoryProviderForT_getStatics(
    env: Env,
    _this: Obj,
) -> Obj {
    if let Some(&g) = STATICS.get() {
        return g as Obj;
    }
    // FindClass in a native resolves through the declaring class's loader: the provider APK's
    let c = jni_call!(
        env,
        FindClass,
        c"com/android/webview/chromium/WebViewChromiumStatics".as_ptr()
    );
    if c.is_null() {
        return NULL;
    }
    let init = jni_call!(env, GetMethodID, c, c"<init>".as_ptr(), c"()V".as_ptr());
    if init.is_null() {
        return NULL;
    }
    let obj = jni_call!(env, NewObjectA, c, init, std::ptr::null());
    if obj.is_null() {
        return NULL;
    }
    let global = jni_call!(env, NewGlobalRef, obj) as usize;
    // a racing thread's instance wins; this one's global ref stays (one object, never freed: the process keeps its Statics)
    *STATICS.get_or_init(|| global) as Obj
}

/// The CDD default UA from the app's Build fields and the engine ([`crate::default_user_agent`]).
fn device_user_agent(env: Env) -> Result<String, String> {
    let f = |class: &CStr, name: &CStr| static_string(env, class, name);
    let (Some(release), Some(model), Some(id)) = (
        f(c"android/os/Build$VERSION", c"RELEASE"),
        f(c"android/os/Build", c"MODEL"),
        f(c"android/os/Build", c"ID"),
    ) else {
        return Err("android.os.Build field is null".into());
    };
    crate::default_user_agent(&crate::ua::Device {
        release: &release,
        model: &model,
        id: &id,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_WebViewChromiumStatics_getDefaultUserAgent(
    env: Env,
    _this: Obj,
    _context: Obj,
) -> Obj {
    match device_user_agent(env) {
        Ok(ua) => new_string(env, &ua),
        Err(e) => {
            if !pending(env) {
                // the engine module is missing or broken: AndroidRuntimeException is what WebViewFactory raises for a provider that cannot load
                tracing::error!("webview: getDefaultUserAgent: {e}");
                throw(env, c"android/util/AndroidRuntimeException", &e);
            }
            NULL
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_Unimplemented_refuse(
    env: Env,
    _class: Obj,
    api: Obj,
) -> Obj {
    let api = string(env, api).unwrap_or_default();
    let c = jni_call!(
        env,
        FindClass,
        c"java/lang/UnsupportedOperationException".as_ptr()
    );
    if c.is_null() {
        return NULL;
    }
    let init = jni_call!(
        env,
        GetMethodID,
        c,
        c"<init>".as_ptr(),
        c"(Ljava/lang/String;)V".as_ptr()
    );
    if init.is_null() {
        return NULL;
    }
    let msg = new_string(env, crate::refuse(&api));
    jni_call!(env, NewObjectA, c, init, [l(msg)].as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_Unimplemented_accept(
    env: Env,
    _class: Obj,
    api: Obj,
) {
    let api = string(env, api).unwrap_or_default();
    crate::refuse(&api);
}

/// Counts `api` and hands `callback` (a `ValueCallback`, may be null) `value`, the contract's failure value, on the calling thread; an exception it throws stays pending for the Java caller.
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_Unimplemented_answer(
    env: Env,
    _class: Obj,
    api: Obj,
    callback: Obj,
    value: Obj,
) {
    let api = string(env, api).unwrap_or_default();
    crate::refuse(&api);
    if !callback.is_null() {
        call_void(
            env,
            callback,
            c"onReceiveValue",
            c"(Ljava/lang/Object;)V",
            &[l(value)],
        );
    }
}

// ---- one WebView ----

/// The native side of one `WebViewProviderImpl` (its `mNative`).
struct Native {
    view: PlatformWebView,
    /// The view's sideband stream as a `native_handle_t` (no fds, the stream's ints): leaked, because the carrier's BufferQueue keeps a non-owning NativeHandle on it
    /// (Surface::dispatchSetSidebandStream, `NativeHandle::create(h, false)`) that may outlive this provider; 20 bytes per WebView.
    sideband: &'static [i32],
    shared: Arc<OnViewThread<Shared>>,
    /// Posts to the WebView's Looper ([`view_poster`]).
    poster: Poster,
    /// The WebSettings values (settings.rs table), any thread ([`put_setting`]).
    settings: Mutex<Settings>,
    /// CookieManager.setAcceptThirdPartyCookies(this view) (= WebSettings.setAcceptThirdPartyCookies), any thread; counted in [`crate::cookies::third_party`] while on.
    third_party: AtomicBool,
    /// WebView.onPause called and onResume not since (WebView.isPaused): the state only; the engine has no per-view pause (webview plan, provider refusals table).
    paused: Cell<bool>,
    /// Global ref to the carrier SurfaceView (add_carrier), 0 before init; deleted at destroy.
    carrier: Cell<usize>,
    /// The carrier's last placement from the UI thread ([`place_in_software_layer`]); None while RenderThread places it.
    software: Cell<Option<Placement>>,
}

/// A carrier placement from the UI thread: position in the window surface, scale, shown.
#[derive(Clone, Copy, PartialEq)]
struct Placement {
    x: i32,
    y: i32,
    scale: (f32, f32),
    shown: bool,
}

impl Native {
    fn set_third_party(&self, on: bool) {
        // the swap is the one transition: two racing setters of one value count it once
        if self.third_party.swap(on, Ordering::AcqRel) != on {
            crate::cookies::third_party(on);
        }
    }
}

/// Chromium's AwSettings rule for WebSettings ("Methods in this class can be called from any thread, including threads created by the client of WebView", AwSettings.java class doc): one lock
/// (`mAwSettingsLock`) around every value, a getter reads under it, a setter stores and updates the engine while holding it, so the engine sees the stores in their order. The engine's `view_*` calls
/// are any-thread (web_engine.rs), so the update runs on the caller's thread instead of AwSettings' blocking hop to the UI thread.
fn put_setting(
    settings: &Mutex<Settings>,
    s: Setting,
    v: SettingValue,
    push: impl FnOnce(WebSetting, &SettingValue),
) {
    let mut values = lock_settings(settings);
    if let Some(e) = s.engine() {
        push(e, &v);
    }
    values.set(s, v);
}

/// The settings lock; a panic while it was held (none expected: the critical sections only store) leaves plain values, still usable.
fn lock_settings(settings: &Mutex<Settings>) -> MutexGuard<'_, Settings> {
    settings.lock().unwrap_or_else(|p| p.into_inner())
}

impl Native {
    /// Stores `v` for `s` and pushes it to the view when the engine has the setting ([`put_setting`]).
    fn put(&self, s: Setting, v: SettingValue) {
        put_setting(&self.settings, s, v, |e, v| self.view.set_setting(e, v));
    }

    fn flag(&self, s: Setting) -> bool {
        lock_settings(&self.settings).flag(s)
    }

    fn int(&self, s: Setting) -> i32 {
        lock_settings(&self.settings).int(s)
    }

    fn text(&self, s: Setting) -> String {
        lock_settings(&self.settings).text(s).to_owned()
    }
}

/// `addJavascriptInterface` objects: name, global ref, the `@JavascriptInterface` method names. Shared with the JavaBridge thread, which looks a call's object up itself (WTC R5: a bridge call
/// never waits for the WebView's thread); a global ref is deleted only under the lock, so a lookup's NewLocalRef under it never sees a deleted one.
type Interfaces = Arc<Mutex<Vec<(String, usize, Vec<String>)>>>;

fn interfaces(i: &Interfaces) -> MutexGuard<'_, Vec<(String, usize, Vec<String>)>> {
    i.lock().unwrap_or_else(|p| p.into_inner())
}

/// What the synchronous getters answer (display-thread plan D5, WTC R3): the engine's state as of the last event delivered here, set before that event's callback runs. Chromium's provider answers
/// them from its browser-side state on the WebView's thread, so a getter inside a callback agrees with the callbacks seen so far. The provider's own loads seed `uri` (read-after-write).
#[derive(Default)]
struct Mirror {
    uri: Option<String>,
    original_uri: Option<String>,
    back: u32,
    forward: u32,
    title: Option<String>,
    progress: i32,
    /// The engine's last reported (back, forward) while a provider history step is pending (Chromium `pending_entry_index_ != -1`): `back` / `forward` already answer from the step. None = none pending.
    committed: Option<(u32, u32)>,
}

impl Mirror {
    /// goBackOrForward(steps) asked the engine to move: answer from the target at once, as Chromium's GetCurrentEntryIndex answers the pending index; an impossible step changes nothing.
    fn go(&mut self, steps: i32) {
        if !self.can_go(steps) {
            return;
        }
        self.committed.get_or_insert((self.back, self.forward));
        let n = steps.unsigned_abs();
        if steps < 0 {
            (self.back, self.forward) = (self.back - n, self.forward + n);
        } else {
            (self.back, self.forward) = (self.back + n, self.forward - n);
        }
    }

    /// The engine's location. During a pending step, counts equal to the pre-step ones are the old entry still committed (the engine has not moved yet) and do not undo the step; any other counts
    /// are the engine's move and end it.
    fn location(
        &mut self,
        uri: Option<String>,
        original_uri: Option<String>,
        back: u32,
        forward: u32,
    ) {
        (self.uri, self.original_uri) = (uri, original_uri);
        if self.committed != Some((back, forward)) {
            self.committed = None;
            (self.back, self.forward) = (back, forward);
        }
    }

    /// The pending step will not commit (stopLoading, a new load): the committed counts answer again (Chromium DiscardPendingEntry). Not on a load failure: WebKit moves its back-forward cursor before
    /// the commit (HistoryController goToItem), so a failed step still reports moved counts, while a failure event can be the cancelled previous load's.
    fn discard(&mut self) {
        if let Some((back, forward)) = self.committed.take() {
            (self.back, self.forward) = (back, forward);
        }
    }

    /// Whether session history has an entry `steps` away from the current one (negative = back); 0 = false, as the engine's history lookup answered before the mirror.
    fn can_go(&self, steps: i32) -> bool {
        match steps.cmp(&0) {
            std::cmp::Ordering::Less => self.back >= steps.unsigned_abs(),
            std::cmp::Ordering::Greater => self.forward >= steps.unsigned_abs(),
            std::cmp::Ordering::Equal => false,
        }
    }

    /// The provider asked the engine to load `uri`: the getters name it until the engine's own location arrives.
    fn seed(&mut self, uri: &str) {
        self.discard();
        self.uri = Some(uri.to_owned());
        self.original_uri = Some(uri.to_owned());
    }
}

/// A view's state on its thread (the WebView's Looper thread): reached there only, by the provider natives and by closures posted to that Looper; `Deref` checks the thread. The Arc holding it may
/// drop on another thread (a post dropped because the Looper quit): `T` is plain Send data, its global refs released by `destroy` on the view's thread.
struct OnViewThread<T: Send> {
    thread: ThreadId,
    value: T,
}

// SAFETY: a `&T` is handed out only on `thread` (Deref), so no two threads share one; T: Send covers the drop elsewhere.
unsafe impl<T: Send> Sync for OnViewThread<T> {}

impl<T: Send> OnViewThread<T> {
    /// `value`, bound to the calling thread.
    fn new(value: T) -> Self {
        Self {
            thread: std::thread::current().id(),
            value,
        }
    }

    /// Whether the calling thread is the bound one (the provider natives check it before any deref: [`provider_native`]).
    fn is_current(&self) -> bool {
        std::thread::current().id() == self.thread
    }
}

impl<T: Send> std::ops::Deref for OnViewThread<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // provider natives refuse other threads before reaching here (provider_native!); a post landing elsewhere is a poster bug: a broken invariant, not a state to handle
        assert_eq!(
            std::thread::current().id(),
            self.thread,
            "webview state reached off the WebView's thread"
        );
        &self.value
    }
}

/// The calling thread's Looper poster: one per thread for its life (atl-looper registers each Poster for the thread's life), so every view of the thread posts through one FIFO. None on a
/// thread without a Looper, or when libandroid's Looper API is missing (the reason logged once per thread).
fn view_poster() -> Option<Poster> {
    thread_poster()
        .inspect_err(|e| tracing::error!("webview: no Looper poster: {e}"))
        .ok()
}

/// [`view_poster`] without the log, for callers to whom a Looper-less thread is normal (a cookie callback from a worker).
fn thread_poster() -> Result<Poster, String> {
    static API: OnceLock<Result<LooperApi, String>> = OnceLock::new();
    thread_local! {
        static POSTER: OnceCell<Result<Poster, String>> = const { OnceCell::new() };
    }
    POSTER.with(|p| {
        p.get_or_init(|| {
            API.get_or_init(|| LooperApi::load().map_err(|e| e.to_string()))
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|api| {
                    let looper = api
                        .thread_looper()
                        .ok_or_else(|| "the thread has no Looper".to_owned())?;
                    Poster::attach(&looper).map_err(|e| e.to_string())
                })
        })
        .clone()
    })
}

/// What the event sink needs: the provider (a weak global ref, so the app's WebView stays collectable).
struct Shared {
    provider: Cell<usize>,
    /// [`Interfaces`].
    interfaces: Interfaces,
    /// [`Mirror`].
    mirror: RefCell<Mirror>,
    /// The view's sideband key (stream ints `[tag, key]`): names the view in `webview[<key>]:` log lines, so an app with several WebViews shows which one loads what and which one is on screen.
    id: Cell<i32>,
    /// Copies of the keys the page was given (dispatchKeyEvent's claim), oldest first: (stamp ns, global ref to the KeyEvent copy, action, keycode). An unhandled report names one by its stamp.
    keys: RefCell<VecDeque<(i64, usize, i32, i32)>>,
    /// Keycodes whose press the page left unhandled while their release had not reached the view yet: that release is reported unhandled when it comes.
    unhandled_presses: RefCell<Vec<i32>>,
    /// This view as an opener: its one pending popup ([`popup::PopupSlot`]).
    popup: RefCell<popup::PopupSlot>,
    /// This view as a popup destination: what it has loaded ([`ContentState`]).
    content: Cell<ContentState>,
    /// This view as an adopted popup: onCloseWindow once, never after destroy.
    close: RefCell<popup::CloseState>,
}

/// Key copies a view keeps at most ([`Shared::keys`]): a report comes one engine round trip after its key (WebKitGTK: after the release), so a few keys are in flight; 32 is a fast typist's second of presses and releases.
/// A handled key is never reported, so the bound is also what evicts those.
const KEPT_KEYS: usize = 32;

/// KeyEvent.ACTION_DOWN / ACTION_UP.
const KEY_ACTION_DOWN: i32 = 0;
const KEY_ACTION_UP: i32 = 1;

/// `provider.mNative` as the view, None after destroy.
fn native<'a>(env: Env, provider: Obj) -> Option<&'a Native> {
    let f = field(env, provider, c"mNative", c"J");
    if f.is_null() {
        return None;
    }
    let p = jni_call!(env, GetLongField, provider, f) as usize as *const Native;
    // SAFETY: mNative is 0 or the Box<Native> createWebView leaked; only destroy (same WebView thread) frees it, clearing the field first.
    unsafe { p.as_ref() }
}

/// The settings' provider's view.
fn settings_native<'a>(env: Env, settings: Obj) -> Option<&'a Native> {
    let p = object_field(
        env,
        settings,
        c"mProvider",
        c"Lcom/android/webview/chromium/WebViewProviderImpl;",
    );
    if p.is_null() { None } else { native(env, p) }
}

/// What the settings defaults depend on, from the WebView's app: `targetSdkVersion`, the INTERNET permission (WebSettings.java:426, :1022, :1061, :1500), and the device user agent (webview plan S5; empty when unknown).
fn app_defaults(env: Env, web_view: Obj) -> AppDefaults {
    let user_agent = device_user_agent(env).unwrap_or_else(|e| {
        tracing::warn!("webview: default user agent not set: {e}");
        String::new()
    });
    let ctx = call_obj(
        env,
        web_view,
        c"getContext",
        c"()Landroid/content/Context;",
        &[],
    );
    if ctx.is_null() {
        return AppDefaults {
            target_sdk: i32::MAX,
            internet: false,
            user_agent,
        };
    }
    let info = call_obj(
        env,
        ctx,
        c"getApplicationInfo",
        c"()Landroid/content/pm/ApplicationInfo;",
        &[],
    );
    let target_sdk = if info.is_null() {
        i32::MAX
    } else {
        let f = field(env, info, c"targetSdkVersion", c"I");
        jni_call!(env, GetIntField, info, f)
    };
    let permission = new_string(env, "android.permission.INTERNET");
    // PackageManager.PERMISSION_GRANTED
    let internet = call_int(
        env,
        ctx,
        c"checkSelfPermission",
        c"(Ljava/lang/String;)I",
        &[l(permission)],
    ) == 0;
    delete_local(env, permission);
    if !info.is_null() {
        delete_local(env, info);
    }
    delete_local(env, ctx);
    AppDefaults {
        target_sdk,
        internet,
        user_agent,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_WebViewChromiumFactoryProviderForT_createWebView(
    env: Env,
    _this: Obj,
    web_view: Obj,
    access: Obj,
) -> Obj {
    let app = app_defaults(env, web_view);
    if pending(env) {
        return NULL;
    }
    // WebView's constructor refuses a thread without a Looper before this runs; a missing Looper API is this build's fault
    let Some(poster) = view_poster() else {
        throw_uoe(env, "WebViewFactoryProvider.createWebView");
        return NULL;
    };
    let interfaces = Interfaces::default();
    let shared = Arc::new(OnViewThread::new(Shared {
        provider: Cell::new(0),
        interfaces: interfaces.clone(),
        mirror: RefCell::default(),
        id: Cell::new(-1),
        keys: RefCell::default(),
        unhandled_presses: RefCell::default(),
        popup: RefCell::default(),
        content: Cell::new(ContentState::Pristine),
        close: RefCell::default(),
    }));
    let sink_shared = Arc::clone(&shared);
    let sink_poster = poster.clone();
    // on the display thread: a bridge prompt goes to the JavaBridge thread with the interface table (WTC R5: U not involved), a divergence is counted here (its diag line stays in input order),
    // every other event to the WebView's Looper in engine order
    let sink = move |ev| {
        let ev = match ev {
            WebEvent::PressNotCancelled => {
                atl_diag::count(atl_diag::DIVERGENCE, INTERCEPT_NO_CANCEL, None);
                return;
            }
            // the bootstrap's query: answered here on the display thread from the shared list (WTC R5: no wait on the WebView's thread); the set as of this document's start, as
            // Android's "not until the page is next (re)loaded" (WebView.java:1888)
            WebEvent::Prompt { message, reply, .. } if message == bridge::QUERY => {
                let list = interfaces.lock().unwrap_or_else(|p| p.into_inner());
                let answer = bridge::interface_list(
                    list.iter().map(|(n, _, ms)| (n.as_str(), ms.as_slice())),
                );
                drop(list);
                return reply.finish(Some(answer));
            }
            WebEvent::Prompt {
                message,
                default,
                reply,
            } => match bridge::parse(&message) {
                Some(call) => return on_bridge_call(&interfaces, call, reply),
                None => WebEvent::Prompt {
                    message,
                    default,
                    reply,
                },
            },
            ev => ev,
        };
        let shared = Arc::clone(&sink_shared);
        sink_poster.post(Box::new(move || on_event(&shared, ev)));
    };
    let view = match PlatformWebEngine::create_view(Box::new(sink)) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("webview: createWebView: {e}");
            throw_uoe(env, "WebViewFactoryProvider.createWebView");
            return NULL;
        }
    };
    // CookieManager.setAcceptThirdPartyCookies javadoc: apps targeting KITKAT (19) or below allow them by default, LOLLIPOP (21) and later do not
    let third_party = app.target_sdk < 21;
    crate::cookies::start();
    sync_proxy(env);
    // the defaults reach the engine before the page can load; the user agent is the device's string (S5)
    let settings = Settings::new(app);
    for (which, value) in settings.engine_values() {
        view.set_setting(which, value);
    }
    if pending(env) {
        return NULL;
    }
    let stream = view.sideband_stream();
    shared.id.set(stream.last().copied().unwrap_or(-1));
    tracing::info!("webview[{}]: created", shared.id.get());
    let handle: Vec<i32> = [
        std::mem::size_of::<window::native_handle>() as i32, // version: sizeof(native_handle_t), as native_handle_create sets it
        0,                                                   // numFds
        stream.len() as i32,                                 // numInts
    ]
    .into_iter()
    .chain(stream)
    .collect();
    let native = Box::into_raw(Box::new(Native {
        view,
        sideband: Box::leak(handle.into_boxed_slice()),
        shared: Arc::clone(&shared),
        poster,
        settings: Mutex::new(settings),
        third_party: AtomicBool::new(false),
        paused: Cell::new(false),
        carrier: Cell::new(0),
        software: Cell::new(None),
    }));
    // SAFETY: just made; the only reference.
    unsafe { &*native }.set_third_party(third_party);
    find_provider_classes(env);
    let c = jni_call!(
        env,
        FindClass,
        c"com/android/webview/chromium/WebViewProviderImpl".as_ptr()
    );
    let init = if c.is_null() {
        std::ptr::null_mut()
    } else {
        jni_call!(
            env,
            GetMethodID,
            c,
            c"<init>".as_ptr(),
            c"(JLandroid/webkit/WebView;Landroid/webkit/WebView$PrivateAccess;)V".as_ptr()
        )
    };
    let obj = if init.is_null() {
        NULL
    } else {
        jni_call!(
            env,
            NewObjectA,
            c,
            init,
            [jvalue { j: native as i64 }, l(web_view), l(access)].as_ptr()
        )
    };
    if obj.is_null() {
        // SAFETY: never handed to Java: this is its only owner
        let n = unsafe { Box::from_raw(native) };
        n.set_third_party(false);
        drop(n);
        return NULL;
    }
    shared
        .provider
        .set(jni_call!(env, NewWeakGlobalRef, obj) as usize);
    obj
}

/// Gives the engine the process's proxy properties when they changed since the last call ([`crate::proxy`]). Calls Java: no exception pending.
fn sync_proxy(env: Env) {
    static APPLIED: Mutex<Option<Option<WebProxy>>> = Mutex::new(None);
    let property = |name: &CStr| -> Option<String> {
        let c = jni_call!(env, FindClass, c"java/lang/System".as_ptr());
        let get = jni_call!(
            env,
            GetStaticMethodID,
            c,
            c"getProperty".as_ptr(),
            c"(Ljava/lang/String;)Ljava/lang/String;".as_ptr()
        );
        let key = jni_call!(env, NewStringUTF, name.as_ptr());
        let value = jni_call!(env, CallStaticObjectMethodA, c, get, [l(key)].as_ptr());
        let text = if value.is_null() {
            None
        } else {
            string(env, value)
        };
        for o in [value, key, c] {
            delete_local(env, o);
        }
        text
    };
    let now = crate::proxy::of_properties(
        property(c"http.proxyHost").as_deref(),
        property(c"http.proxyPort").as_deref(),
        property(c"http.nonProxyHosts").as_deref(),
    );
    let mut applied = APPLIED.lock().unwrap_or_else(|p| p.into_inner());
    if applied.as_ref() == Some(&now) {
        return;
    }
    match PlatformWebEngine::set_proxy(now.as_ref()) {
        Ok(()) => *applied = Some(now),
        Err(e) => tracing::error!("webview: proxy not set: {e}"),
    }
}

/// One engine event on the WebView's thread (posted there by the sink), to the app's clients in the engine's order (onPageStarted first; title/progress as they come).
fn on_event(shared: &Shared, ev: WebEvent) {
    match ev {
        WebEvent::Location {
            uri,
            original_uri,
            back,
            forward,
        } => {
            shared
                .mirror
                .borrow_mut()
                .location(uri, original_uri, back, forward);
            return;
        }
        // not a bridge call (the sink sends those to the JavaBridge thread): WebChromeClient.onJsPrompt dispatch is a later slice, counted; answered null
        WebEvent::Prompt { reply, .. } => {
            crate::refuse("WebChromeClient.onJsPrompt");
            return reply.finish(None);
        }
        WebEvent::Title(ref t) => shared.mirror.borrow_mut().title = Some(t.clone()),
        WebEvent::Progress(p) => shared.mirror.borrow_mut().progress = p,
        _ => {}
    }
    let Some(env) = env_now() else { return };
    if let WebEvent::UnhandledKey(t) = ev {
        return on_unhandled_key(env, shared, t);
    }
    if let WebEvent::Navigation { request, reply } = ev {
        let take = on_navigation(env, shared, &request);
        tracing::info!(
            "webview[{}]: override {} -> {}",
            shared.id.get(),
            bridge::log_origin(&request.uri),
            if take { "cancelled" } else { "allowed" }
        );
        return reply.finish(take);
    }
    let ev = match ev {
        WebEvent::PopupRequested { token, gesture } => {
            return on_popup_requested(env, shared, token, gesture);
        }
        WebEvent::PopupCancelled { token } => {
            return shared.popup.borrow_mut().engine_cancelled(token);
        }
        WebEvent::PopupClosed => return on_popup_closed(env, shared),
        WebEvent::RenderProcessGone { crashed } => {
            return on_render_process_gone(env, shared, crashed);
        }
        ev => ev,
    };
    match &ev {
        WebEvent::LoadStarted(url) => {
            tracing::info!(
                "webview[{}]: page started {}",
                shared.id.get(),
                bridge::log_origin(url)
            )
        }
        WebEvent::LoadFinished(url) => {
            tracing::info!(
                "webview[{}]: page finished {}",
                shared.id.get(),
                bridge::log_origin(url)
            )
        }
        // the engine's reason, else a failed main-frame load is indistinguishable from a finished one in the log (both end in page finished)
        WebEvent::LoadFailed { uri, message, kind } => {
            tracing::info!(
                "webview[{}]: load failed {} {kind:?}: {message}",
                shared.id.get(),
                bridge::log_origin(uri)
            )
        }
        _ => {}
    }
    let provider = jni_call!(env, NewLocalRef, shared.provider.get() as Obj);
    if provider.is_null() {
        return; // the app's WebView was collected
    }
    let web_view = object_field(env, provider, c"mWebView", c"Landroid/webkit/WebView;");
    let client = object_field(
        env,
        provider,
        c"mWebViewClient",
        c"Landroid/webkit/WebViewClient;",
    );
    let chrome = object_field(
        env,
        provider,
        c"mWebChromeClient",
        c"Landroid/webkit/WebChromeClient;",
    );
    match ev {
        WebEvent::Download {
            url,
            content_disposition,
            mime_type,
            content_length,
        } => on_download(
            env,
            provider,
            &[&url, &content_disposition, &mime_type],
            content_length,
        ),
        WebEvent::LoadStarted(url) if !client.is_null() => {
            let u = new_string(env, &url);
            call_void(
                env,
                client,
                c"onPageStarted",
                c"(Landroid/webkit/WebView;Ljava/lang/String;Landroid/graphics/Bitmap;)V",
                &[l(web_view), l(u), l(NULL)],
            );
        }
        WebEvent::LoadFinished(url) if !client.is_null() => {
            let u = new_string(env, &url);
            call_void(
                env,
                client,
                c"onPageFinished",
                c"(Landroid/webkit/WebView;Ljava/lang/String;)V",
                &[l(web_view), l(u)],
            );
        }
        // Chromium reports no error for an aborted load (a newer navigation replaced it)
        WebEvent::LoadFailed {
            kind: LoadError::Cancelled,
            ..
        } => {}
        WebEvent::LoadFailed { uri, message, kind } if !client.is_null() => {
            let code = error_code(kind);
            // the main frame's load (the engine reports no subframe failure); WebViewClient's default forwards it to the deprecated (code, description, url) overload for the main frame
            let request = new_request(
                env,
                &NavigationRequest {
                    uri,
                    method: "GET".into(),
                    main_frame: true,
                    redirect: false,
                    gesture: false,
                },
            );
            let error = new_error(env, code, &message);
            if !request.is_null() && !error.is_null() {
                call_void(
                    env,
                    client,
                    c"onReceivedError",
                    c"(Landroid/webkit/WebView;Landroid/webkit/WebResourceRequest;Landroid/webkit/WebResourceError;)V",
                    &[l(web_view), l(request), l(error)],
                );
            }
            delete_local(env, request);
            delete_local(env, error);
        }
        WebEvent::Title(t) if !chrome.is_null() => {
            let s = new_string(env, &t);
            call_void(
                env,
                chrome,
                c"onReceivedTitle",
                c"(Landroid/webkit/WebView;Ljava/lang/String;)V",
                &[l(web_view), l(s)],
            );
        }
        WebEvent::Progress(p) if !chrome.is_null() => {
            call_void(
                env,
                chrome,
                c"onProgressChanged",
                c"(Landroid/webkit/WebView;I)V",
                &[l(web_view), jvalue { i: p }],
            );
        }
        _ => {}
    }
    raise_uncaught(env);
    for o in [provider, web_view, client, chrome] {
        delete_local(env, o);
    }
}

/// WebViewClient.shouldOverrideUrlLoading(WebView, WebResourceRequest) for a navigation the page, the user or a redirect started: true = the app took the URL. The app's client, or the provider's
/// default instance (WebView.getWebViewClient's "default client if not yet set", whose answer is false). An exception the client throws is raised on the UI thread after the answer: false.
fn on_navigation(env: Env, shared: &Shared, r: &NavigationRequest) -> bool {
    sync_proxy(env);
    let provider = jni_call!(env, NewLocalRef, shared.provider.get() as Obj);
    if provider.is_null() {
        return false; // the app's WebView was collected
    }
    let web_view = object_field(env, provider, c"mWebView", c"Landroid/webkit/WebView;");
    let client = object_field(
        env,
        provider,
        c"mWebViewClient",
        c"Landroid/webkit/WebViewClient;",
    );
    let request = if client.is_null() {
        NULL
    } else {
        new_request(env, r)
    };
    let take = !request.is_null()
        && call_bool(
            env,
            client,
            c"shouldOverrideUrlLoading",
            c"(Landroid/webkit/WebView;Landroid/webkit/WebResourceRequest;)Z",
            &[l(web_view), l(request)],
        );
    let threw = pending(env);
    raise_uncaught(env);
    for o in [provider, web_view, client, request] {
        delete_local(env, o);
    }
    take && !threw
}

/// The provider's WebResourceRequest for `r` (WebResourceRequestImpl: a value holder; no request headers: the engine's navigation request exposes none before it is sent).
fn new_request(env: Env, r: &NavigationRequest) -> Obj {
    let Some(&c) = REQUEST_CLASS.get() else {
        return NULL;
    };
    let c = c as Obj;
    let init = jni_call!(
        env,
        GetMethodID,
        c,
        c"<init>".as_ptr(),
        c"(Ljava/lang/String;ZZZLjava/lang/String;)V".as_ptr()
    );
    let (url, method) = (new_string(env, &r.uri), new_string(env, &r.method));
    let z = |b: bool| jvalue { z: u8::from(b) };
    let obj = if init.is_null() {
        NULL
    } else {
        jni_call!(
            env,
            NewObjectA,
            c,
            init,
            [
                l(url),
                z(r.main_frame),
                z(r.redirect),
                z(r.gesture),
                l(method)
            ]
            .as_ptr()
        )
    };
    for o in [url, method] {
        delete_local(env, o);
    }
    obj
}

/// The provider's WebResourceError for an onReceivedError (WebResourceErrorImpl: a value holder).
fn new_error(env: Env, code: i32, description: &str) -> Obj {
    let Some(&c) = ERROR_CLASS.get() else {
        return NULL;
    };
    let c = c as Obj;
    let init = jni_call!(
        env,
        GetMethodID,
        c,
        c"<init>".as_ptr(),
        c"(ILjava/lang/String;)V".as_ptr()
    );
    if init.is_null() {
        return NULL;
    }
    let d = new_string(env, description);
    let obj = jni_call!(
        env,
        NewObjectA,
        c,
        init,
        [jvalue { i: code }, l(d)].as_ptr()
    );
    delete_local(env, d);
    obj
}

/// WebResourceRequestImpl / WebResourceErrorImpl as global refs, found at the first createWebView: a native called from the provider's Java finds the provider's classes; an engine event on the
/// GLib loop has no such caller frame, so FindClass there would search the boot class loader.
static REQUEST_CLASS: OnceLock<usize> = OnceLock::new();
static ERROR_CLASS: OnceLock<usize> = OnceLock::new();

fn find_provider_classes(env: Env) {
    for (cell, name) in [
        (
            &REQUEST_CLASS,
            c"com/android/webview/chromium/WebResourceRequestImpl",
        ),
        (
            &ERROR_CLASS,
            c"com/android/webview/chromium/WebResourceErrorImpl",
        ),
    ] {
        if cell.get().is_some() {
            continue;
        }
        let c = jni_call!(env, FindClass, name.as_ptr());
        if c.is_null() {
            jni_call!(env, ExceptionClear);
            tracing::error!(
                "webview: provider class {name:?} missing: its client callbacks are not made"
            );
            continue;
        }
        let _ = cell.set(jni_call!(env, NewGlobalRef, c) as usize);
        delete_local(env, c);
    }
}

/// A navigation the engine handed over as a download: DownloadListener.onDownloadStart(url, userAgent, contentDisposition, mimetype, contentLength), the user agent being the view's
/// (WebSettings.getUserAgentString); without a listener nothing happens (the engine already dropped the navigation, the page stays).
fn on_download(env: Env, provider: Obj, [url, disposition, mime]: &[&str; 3], length: i64) {
    let listener = object_field(
        env,
        provider,
        c"mDownloadListener",
        c"Landroid/webkit/DownloadListener;",
    );
    if listener.is_null() {
        tracing::info!("webview: download {url} ({mime}) with no DownloadListener: dropped");
        return;
    }
    let ua = native(env, provider)
        .map(|n| n.text(Setting::UserAgentString))
        .unwrap_or_default();
    let args: Vec<Obj> = [*url, &ua, *disposition, *mime]
        .iter()
        .map(|s| new_string(env, s))
        .collect();
    call_void(
        env,
        listener,
        c"onDownloadStart",
        c"(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;J)V",
        &[
            l(args[0]),
            l(args[1]),
            l(args[2]),
            l(args[3]),
            jvalue { j: length },
        ],
    );
    for o in args.into_iter().chain([listener]) {
        delete_local(env, o);
    }
}

/// A page's bridge call (a `prompt` [`bridge::parse`] read), on the display thread and without JNI: it goes to the JavaBridge thread with the view's interfaces.
fn on_bridge_call(interfaces: &Interfaces, call: bridge::Call, reply: Box<dyn PromptReply>) {
    let job = Job {
        interfaces: interfaces.clone(),
        call,
        reply,
    };
    if let Err(mpsc::SendError(job)) = bridge_thread().send(job) {
        job.reply
            .finish(Some(bridge::reply_error(bridge::JAVA_EXCEPTION)));
    }
}

/// One bridge call for the JavaBridge thread, which finds `call.object` in `interfaces` itself.
struct Job {
    interfaces: Interfaces,
    call: bridge::Call,
    reply: Box<dyn PromptReply>,
}

/// The call's object as a local ref on the bridge thread, None when the page names one not (or no longer) added: Chromium answers that as a missing method.
fn bridge_object(env: Env, job: &Job) -> Option<Obj> {
    let list = interfaces(&job.interfaces);
    let (_, global, _) = list.iter().find(|(name, ..)| *name == job.call.object)?;
    // under the lock: the owner deletes a global ref only while holding it
    let local = jni_call!(env, NewLocalRef, *global as Obj);
    (!local.is_null()).then_some(local)
}

/// The JavaBridge thread (Chromium runs injected-object methods on such a background thread, not the UI thread), started on first use.
fn bridge_thread() -> &'static mpsc::Sender<Job> {
    static TX: OnceLock<mpsc::Sender<Job>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new()
            .name("JavaBridge".into())
            .spawn(move || {
                let vm = vm();
                let mut env: *mut *const JNINativeInterface = std::ptr::null_mut();
                // the Java thread's name (Thread.getName), which an attach without one makes "Thread-<n>"; the OS name above is the native one
                let mut args = generated::JavaVMAttachArgs {
                    version: JNI_VERSION_1_6,
                    name: c"JavaBridge".as_ptr().cast_mut(),
                    group: NULL,
                };
                // SAFETY: ART's JavaVM; a daemon attach so the bridge never holds the process open; `args` outlives the call.
                let attached = unsafe { (**vm).AttachCurrentThreadAsDaemon }.is_some_and(
                    |attach| unsafe { attach(vm, &mut env, (&raw mut args).cast()) } == 0,
                );
                if !attached {
                    tracing::error!("webview: JavaBridge thread cannot attach to the VM");
                    return;
                }
                for job in rx {
                    let answer = match bridge_object(env, &job) {
                        Some(object) => {
                            let a = invoke(env, object, &job.call);
                            delete_local(env, object);
                            a
                        }
                        None => bridge::reply_error(bridge::JAVA_EXCEPTION),
                    };
                    job.reply.finish(Some(answer));
                }
            });
        if let Err(e) = spawned {
            tracing::error!("webview: JavaBridge thread: {e}");
        }
        tx
    })
}

/// Runs `call` on `object` (reflection: Chromium's rules, [`bridge`]) and returns the prompt answer.
fn invoke(env: Env, object: Obj, call: &bridge::Call) -> String {
    jni_call!(env, PushLocalFrame, 64);
    let answer = invoke_in_frame(env, object, call).unwrap_or_else(|| {
        jni_call!(env, ExceptionClear);
        bridge::reply_error(bridge::JAVA_EXCEPTION)
    });
    jni_call!(env, PopLocalFrame, NULL);
    answer
}

fn invoke_in_frame(env: Env, object: Obj, call: &bridge::Call) -> Option<String> {
    let m = find_method(env, object, &call.method, Some(call.args.len()))?;
    let params = call_obj(env, m, c"getParameterTypes", c"()[Ljava/lang/Class;", &[]);
    let object_class = jni_call!(env, FindClass, c"java/lang/Object".as_ptr());
    let args = jni_call!(
        env,
        NewObjectArray,
        call.args.len() as i32,
        object_class,
        NULL
    );
    for (i, v) in call.args.iter().enumerate() {
        let ty = jni_call!(env, GetObjectArrayElement, params, i as i32);
        let name = string(
            env,
            call_obj(env, ty, c"getName", c"()Ljava/lang/String;", &[]),
        )?;
        let boxed = box_arg(env, bridge::convert(&name, v));
        jni_call!(env, SetObjectArrayElement, args, i as i32, boxed);
    }
    let ret = call_obj(
        env,
        m,
        c"invoke",
        c"(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;",
        &[l(object), l(args)],
    );
    if pending(env) {
        return None;
    }
    let ret_type = call_obj(env, m, c"getReturnType", c"()Ljava/lang/Class;", &[]);
    let ret_name = string(
        env,
        call_obj(env, ret_type, c"getName", c"()Ljava/lang/String;", &[]),
    )?;
    if ret_name == "void" {
        return Some(bridge::reply_value(None));
    }
    if ret.is_null() {
        return Some(bridge::reply_value(Some("null".into())));
    }
    let class = call_obj(env, ret, c"getClass", c"()Ljava/lang/Class;", &[]);
    let class = string(
        env,
        call_obj(env, class, c"getName", c"()Ljava/lang/String;", &[]),
    )?;
    let text = string(
        env,
        call_obj(env, ret, c"toString", c"()Ljava/lang/String;", &[]),
    )?;
    Some(bridge::reply_value(bridge::result_json(&class, &text)))
}

/// The first public `@JavascriptInterface` method of `object` named `name` (with `arity` parameters when given), as a java.lang.reflect.Method local ref.
fn find_method(env: Env, object: Obj, name: &str, arity: Option<usize>) -> Option<Obj> {
    let annotation = jni_call!(
        env,
        FindClass,
        c"android/webkit/JavascriptInterface".as_ptr()
    );
    let class = call_obj(env, object, c"getClass", c"()Ljava/lang/Class;", &[]);
    let methods = call_obj(
        env,
        class,
        c"getMethods",
        c"()[Ljava/lang/reflect/Method;",
        &[],
    );
    if annotation.is_null() || methods.is_null() {
        return None;
    }
    let n = jni_call!(env, GetArrayLength, methods);
    (0..n).find_map(|i| {
        let m = jni_call!(env, GetObjectArrayElement, methods, i);
        let ok = string(
            env,
            call_obj(env, m, c"getName", c"()Ljava/lang/String;", &[]),
        )
        .as_deref()
            == Some(name)
            && call_bool(
                env,
                m,
                c"isAnnotationPresent",
                c"(Ljava/lang/Class;)Z",
                &[l(annotation)],
            )
            && arity.is_none_or(|a| {
                let p = call_obj(env, m, c"getParameterTypes", c"()[Ljava/lang/Class;", &[]);
                jni_call!(env, GetArrayLength, p) as usize == a
            });
        if ok {
            Some(m)
        } else {
            delete_local(env, m);
            None
        }
    })
}

/// The names of `object`'s public `@JavascriptInterface` methods (the only ones a page may call, since API 17).
fn interface_methods(env: Env, object: Obj) -> Vec<String> {
    jni_call!(env, PushLocalFrame, 64);
    let annotation = jni_call!(
        env,
        FindClass,
        c"android/webkit/JavascriptInterface".as_ptr()
    );
    let class = call_obj(env, object, c"getClass", c"()Ljava/lang/Class;", &[]);
    let methods = call_obj(
        env,
        class,
        c"getMethods",
        c"()[Ljava/lang/reflect/Method;",
        &[],
    );
    let mut names = Vec::new();
    if !annotation.is_null() && !methods.is_null() {
        for i in 0..jni_call!(env, GetArrayLength, methods) {
            let m = jni_call!(env, GetObjectArrayElement, methods, i);
            if call_bool(
                env,
                m,
                c"isAnnotationPresent",
                c"(Ljava/lang/Class;)Z",
                &[l(annotation)],
            ) && let Some(n) = string(
                env,
                call_obj(env, m, c"getName", c"()Ljava/lang/String;", &[]),
            ) && !names.contains(&n)
            {
                names.push(n);
            }
            delete_local(env, m);
        }
    }
    jni_call!(env, PopLocalFrame, NULL);
    names
}

/// A converted argument boxed for Method.invoke.
fn box_arg(env: Env, a: bridge::Arg) -> Obj {
    use bridge::Arg;
    let boxed = |class: &CStr, sig: &CStr, v: jvalue| {
        let c = jni_call!(env, FindClass, class.as_ptr());
        let m = jni_call!(env, GetStaticMethodID, c, c"valueOf".as_ptr(), sig.as_ptr());
        jni_call!(env, CallStaticObjectMethodA, c, m, [v].as_ptr())
    };
    match a {
        Arg::Int(i) => boxed(
            c"java/lang/Integer",
            c"(I)Ljava/lang/Integer;",
            jvalue { i },
        ),
        Arg::Long(j) => boxed(c"java/lang/Long", c"(J)Ljava/lang/Long;", jvalue { j }),
        Arg::Short(s) => boxed(c"java/lang/Short", c"(S)Ljava/lang/Short;", jvalue { s }),
        Arg::Byte(b) => boxed(c"java/lang/Byte", c"(B)Ljava/lang/Byte;", jvalue { b }),
        Arg::Char(c) => boxed(
            c"java/lang/Character",
            c"(C)Ljava/lang/Character;",
            jvalue { c },
        ),
        Arg::Float(f) => boxed(c"java/lang/Float", c"(F)Ljava/lang/Float;", jvalue { f }),
        Arg::Double(d) => boxed(c"java/lang/Double", c"(D)Ljava/lang/Double;", jvalue { d }),
        Arg::Bool(z) => boxed(
            c"java/lang/Boolean",
            c"(Z)Ljava/lang/Boolean;",
            jvalue { z: z as u8 },
        ),
        Arg::Str(Some(s)) => new_string(env, &s),
        Arg::Str(None) | Arg::Null => NULL,
    }
}

/// Rebuilds the document-start scripts from the interfaces (takes effect on the next load, as Android documents for addJavascriptInterface).
/// The view's document-start scripts: the bootstrap while it has an interface, none otherwise (a page of a view without interfaces pays no query). The bootstrap reads the list itself.
fn refresh_scripts(n: &Native) {
    let any = !interfaces(&n.shared.interfaces).is_empty();
    let scripts = if any {
        vec![bridge::bootstrap()]
    } else {
        Vec::new()
    };
    n.view.set_user_scripts(&scripts);
}

fn add_interface(env: Env, n: &Native, object: Obj, name: &str) {
    let methods = interface_methods(env, object);
    let global = jni_call!(env, NewGlobalRef, object) as usize;
    let mut list = interfaces(&n.shared.interfaces);
    if let Some(i) = list.iter().position(|(nm, ..)| nm == name) {
        let (_, old, _) = list.remove(i);
        jni_call!(env, DeleteGlobalRef, old as Obj);
    }
    list.push((name.to_owned(), global, methods));
    drop(list);
    refresh_scripts(n);
}

// ---- the carrier layer (webview plan S2.2 amended) ----

/// A new object of `class` through constructor `sig` (private ones too), or null with an exception pending.
fn new_object(env: Env, class: &CStr, sig: &CStr, args: &[jvalue]) -> Obj {
    let c = jni_call!(env, FindClass, class.as_ptr());
    if c.is_null() {
        return NULL;
    }
    let init = jni_call!(env, GetMethodID, c, c"<init>".as_ptr(), sig.as_ptr());
    let o = if init.is_null() {
        NULL
    } else {
        jni_call!(env, NewObjectA, c, init, args.as_ptr())
    };
    delete_local(env, c);
    o
}

/// Adds the carrier of `provider`'s view: a SurfaceView filling the WebView (WebView is an AbsoluteLayout), whose holder's LayerCallback sets the view's sideband stream on each new Surface.
/// SurfaceView brings the rest: its layer below the window, the hole hwui leaves there, the layer following the view's position.
/// A transient view (`ViewGroup.addTransientView`), not a child: drawn and attached with the WebView, but outside getChildCount / getChildAt / removeView*, so the app sees only its own children
/// as on AOSP (Chromium draws through a functor and adds none). A real child was index 0, and an SDK removing its own loading child by index removed the page (Battle Cats TW consent dialog).
/// The price: transients are not laid out and get no visibility dispatch, so the provider lays it out ([`Native::carrier`], sizeChanged) and forwards window visibility (onWindowVisibilityChanged);
/// a hidden ancestor needs nothing: the carrier's RenderNode is not drawn, and SurfaceView.positionLost hides the layer.
fn add_carrier(env: Env, provider: Obj, n: &Native) {
    jni_call!(env, PushLocalFrame, 16);
    let web_view = object_field(env, provider, c"mWebView", c"Landroid/webkit/WebView;");
    let context = call_obj(
        env,
        web_view,
        c"getContext",
        c"()Landroid/content/Context;",
        &[],
    );
    let carrier = new_object(
        env,
        c"android/view/SurfaceView",
        c"(Landroid/content/Context;)V",
        &[l(context)],
    );
    let callback = new_object(
        env,
        c"com/android/webview/chromium/LayerCallback",
        c"(Lcom/android/webview/chromium/WebViewProviderImpl;)V",
        &[l(provider)],
    );
    if !pending(env) && !carrier.is_null() && !callback.is_null() {
        let holder = call_obj(
            env,
            carrier,
            c"getHolder",
            c"()Landroid/view/SurfaceHolder;",
            &[],
        );
        call_void(
            env,
            holder,
            c"addCallback",
            c"(Landroid/view/SurfaceHolder$Callback;)V",
            &[l(callback)],
        );
        // index 0: drawn before the app's own children, which stay above the page as over Chromium's content
        call_void(
            env,
            web_view,
            c"addTransientView",
            c"(Landroid/view/View;I)V",
            &[l(carrier), jvalue { i: 0 }],
        );
        if !pending(env) {
            n.carrier
                .set(jni_call!(env, NewGlobalRef, carrier) as usize);
        }
    }
    jni_call!(env, PopLocalFrame, NULL);
}

/// The carrier, as a local ref (null before init or after destroy).
fn carrier(env: Env, n: &Native) -> Obj {
    match n.carrier.get() {
        0 => NULL,
        g => jni_call!(env, NewLocalRef, g as Obj),
    }
}

/// libandroid's `ANativeWindow_fromSurface` (NDK: the Surface's window, one reference taken), looked up once.
fn window_from_surface() -> Result<WindowFromSurface, String> {
    static F: OnceLock<Result<usize, String>> = OnceLock::new();
    let f = F
        .get_or_init(|| {
            // SAFETY: dlopen/dlsym with NUL-terminated names; libandroid.so is on every app's library path (the runtime's LD_LIBRARY_PATH) and stays loaded (no dlclose).
            unsafe {
                let lib = libc::dlopen(c"libandroid.so".as_ptr(), libc::RTLD_NOW);
                if lib.is_null() {
                    return Err("dlopen libandroid.so failed".into());
                }
                let sym = libc::dlsym(lib, c"ANativeWindow_fromSurface".as_ptr());
                if sym.is_null() {
                    return Err("libandroid.so has no ANativeWindow_fromSurface".into());
                }
                Ok(sym as usize)
            }
        })
        .clone()?;
    // SAFETY: the NDK's prototype `ANativeWindow* ANativeWindow_fromSurface(JNIEnv*, jobject)` (android/native_window_jni.h).
    Ok(unsafe { std::mem::transmute::<usize, WindowFromSurface>(f) })
}

type WindowFromSurface = unsafe extern "C" fn(Env, Obj) -> *mut window::ANativeWindow;

/// `native_window_set_sideband_stream(window(surface), handle)` (system/window.h): libgui's Surface hands it to BLASTBufferQueue, which sets it on the carrier's layer (eSidebandStreamChanged).
fn set_sideband(env: Env, surface: Obj, handle: &'static [i32]) -> Result<(), String> {
    if surface.is_null() {
        return Err("no Surface".into());
    }
    let from_surface = window_from_surface()?;
    // SAFETY: a live Surface local ref on a thread with this env.
    let w = unsafe { from_surface(env, surface) };
    if w.is_null() {
        return Err("ANativeWindow_fromSurface returned null".into());
    }
    // SAFETY: `w` is a live window holding the reference fromSurface took; `perform` is variadic and this op's one argument is a `native_handle_t*` (window.h), whose memory is 'static.
    // decRef is ANativeWindow_release's call (the reference fromSurface took).
    let r = unsafe {
        let r = match (*w).perform {
            Some(perform) => perform(
                w,
                window::NATIVE_WINDOW_SET_SIDEBAND_STREAM as i32,
                handle.as_ptr(),
            ),
            None => i32::MIN,
        };
        if let Some(dec) = (*w).common.decRef {
            dec(&raw mut (*w).common);
        }
        r
    };
    match r {
        0 => Ok(()),
        i32::MIN => Err("the window has no perform hook".into()),
        e => Err(format!("NATIVE_WINDOW_SET_SIDEBAND_STREAM: {e}")),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_LayerCallback_surfaceCreated(
    env: Env,
    this: Obj,
    holder: Obj,
) {
    let provider = object_field(
        env,
        this,
        c"mProvider",
        c"Lcom/android/webview/chromium/WebViewProviderImpl;",
    );
    let Some(n) = (!provider.is_null())
        .then(|| native(env, provider))
        .flatten()
    else {
        return; // destroyed: the carrier shows nothing
    };
    let surface = call_obj(env, holder, c"getSurface", c"()Landroid/view/Surface;", &[]);
    match set_sideband(env, surface, n.sideband) {
        Ok(()) => tracing::info!("webview: carrier stream set {:?}", &n.sideband[3..]),
        Err(e) => tracing::error!("webview: carrier stream not set: {e}"),
    }
    delete_local(env, surface);
    delete_local(env, provider);
}

/// Declares one provider native whose body gets `(env, &Native, args...)`; after destroy it returns `$default` (Chromium logs and ignores calls on a destroyed WebView).
macro_rules! provider_native {
    ($sym:ident, ($env:ident, $n:ident $(, $p:ident: $t:ty)*) -> $ret:ty = $default:expr, $body:block) => {
        #[allow(clippy::unused_unit)] // `-> ()` keeps one macro shape for void and valued natives
        #[unsafe(no_mangle)]
        pub extern "C" fn $sym($env: Env, this: Obj $(, $p: $t)*) -> $ret {
            let Some($n) = native($env, this) else { return $default };
            if !$n.shared.is_current() {
                off_thread($env);
                return $default;
            }
            $body
        }
    };
}

/// A provider method called off the WebView's thread. AOSP WebView.checkThread throws for apps targeting SDK >= 18 before the provider is reached and only logs below that, then calls the provider
/// (WebView.java checkThread, `sEnforceThreadChecking`); Chromium's provider then throws to the caller whatever the target (WebViewChromium.checkThread: `new IllegalStateException("Calling methods
/// on another thread than the UI thread.")`). Its second step, the same exception rethrown on the UI looper to end the app, is not mirrored: an exception at the call is what the app can handle.
fn off_thread(env: Env) {
    throw(
        env,
        c"java/lang/IllegalStateException",
        "Calling methods on another thread than the UI thread.",
    );
}

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_init, (env, n, interfaces: Obj, private_browsing: u8) -> () = (), {
    if private_browsing != 0 {
        // Chromium's WebViewChromium.init for apps targeting KitKat and later
        return throw(env, c"java/lang/IllegalArgumentException", "Private browsing is not supported in WebView.");
    }
    let provider = jni_call!(env, NewLocalRef, n.shared.provider.get() as Obj);
    add_carrier(env, provider, n);
    delete_local(env, provider);
    if pending(env) {
        return;
    }
    if interfaces.is_null() {
        return;
    }
    let entries = call_obj(env, interfaces, c"entrySet", c"()Ljava/util/Set;", &[]);
    let it = call_obj(env, entries, c"iterator", c"()Ljava/util/Iterator;", &[]);
    while call_bool(env, it, c"hasNext", c"()Z", &[]) {
        let e = call_obj(env, it, c"next", c"()Ljava/lang/Object;", &[]);
        let k = call_obj(env, e, c"getKey", c"()Ljava/lang/Object;", &[]);
        let v = call_obj(env, e, c"getValue", c"()Ljava/lang/Object;", &[]);
        if let Some(name) = string(env, k) && !v.is_null() {
            add_interface(env, n, v, &name);
        }
        for o in [e, k, v] {
            delete_local(env, o);
        }
    }
});

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_WebViewProviderImpl_destroy(
    env: Env,
    this: Obj,
) {
    let f = field(env, this, c"mNative", c"J");
    if f.is_null() {
        return;
    }
    let p = jni_call!(env, GetLongField, this, f) as usize as *mut Native;
    if p.is_null() {
        return;
    }
    jni_call!(env, SetLongField, this, f, 0);
    // SAFETY: the Box createWebView leaked; the field is cleared first, so no native reaches it again.
    let n = unsafe { Box::from_raw(p) };
    tracing::info!("webview[{}]: destroyed", n.shared.id.get());
    // the engine drops a pending popup with the view; a close report after this is not the app's
    n.shared.popup.borrow_mut().destroyed();
    n.shared.close.borrow_mut().destroy();
    n.set_third_party(false);
    // under the lock ([`Interfaces`])
    for (_, g, _) in interfaces(&n.shared.interfaces).drain(..) {
        jni_call!(env, DeleteGlobalRef, g as Obj);
    }
    if n.carrier.get() != 0 {
        jni_call!(env, DeleteGlobalRef, n.carrier.replace(0) as Obj);
    }
    jni_call!(
        env,
        DeleteWeakGlobalRef,
        n.shared.provider.replace(0) as Obj
    );
    drop(n);
}

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_loadUrl, (env, n, url: Obj, headers: Obj) -> () = (), {
    started(n);
    if !headers.is_null() && !call_bool(env, headers, c"isEmpty", c"()Z", &[]) {
        return throw_uoe(env, "WebViewProvider.loadUrl(additionalHttpHeaders)");
    }
    match string(env, url) {
        Some(u) => {
            tracing::info!("webview[{}]: loadUrl {}", n.shared.id.get(), bridge::log_origin(&u));
            // a javascript: URL runs in the current document and leaves the page's load going (Chromium); an SDK injecting from onPageStarted otherwise aborts the page it injects into
            // (AB2's settings WebView, `load failed ... Cancelled`). A string result replacing the document (Chromium, targetSdk >= K) is not modelled.
            match bridge::javascript_source(&u) {
                Some(script) => n.view.evaluate_javascript(&script, Box::new(|_| {})),
                None => {
                    n.shared.mirror.borrow_mut().seed(&u);
                    sync_proxy(env);
                    n.view.load_uri(&u)
                }
            }
        }
        None => tracing::warn!("webview: loadUrl(null) ignored"),
    }
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_loadData, (env, n, data: Obj, mime: Obj, encoding: Obj) -> () = (), {
    started(n);
    let data = string(env, data).unwrap_or_default();
    let url = bridge::data_url(&data, string(env, mime).as_deref(), string(env, encoding).as_deref());
    n.shared.mirror.borrow_mut().seed(&url);
    sync_proxy(env);
    n.view.load_uri(&url);
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_loadDataWithBaseURL, (env, n, base: Obj, data: Obj, mime: Obj, encoding: Obj, history: Obj) -> () = (), {
    started(n);
    let data = string(env, data).unwrap_or_default();
    let mime = string(env, mime);
    let encoding = string(env, encoding);
    let base = string(env, base).filter(|b| !b.is_empty());
    tracing::info!("webview[{}]: loadDataWithBaseURL base {}", n.shared.id.get(), base.as_deref().map_or("<none>".to_owned(), bridge::log_origin));
    if !history.is_null() {
        crate::refuse("WebViewProvider.loadDataWithBaseURL(historyUrl)");
    }
    match base {
        // a data: base makes it loadData (Chromium's AwContents.loadDataWithBaseURL)
        Some(b) if b.starts_with("data:") => {
            let url = bridge::data_url(&data, mime.as_deref(), encoding.as_deref());
            n.shared.mirror.borrow_mut().seed(&url);
            sync_proxy(env);
            n.view.load_uri(&url);
        }
        b => {
            let base = b.as_deref().unwrap_or("about:blank");
            n.shared.mirror.borrow_mut().seed(base);
            sync_proxy(env);
            n.view.load_bytes(
                data.as_bytes(),
                mime.as_deref().filter(|m| !m.is_empty()).unwrap_or("text/html"),
                // the Java String is UTF-16; it crosses as UTF-8 whatever charset the caller named
                "UTF-8",
                base,
            );
        }
    }
});

/// atl-diag key of a failed evaluateJavascript (counted `refused`).
const EVALUATE_API: &str = "webview.evaluate-javascript";

/// The app's ValueCallback value: the JSON result, or "null" for a failure (Chromium's value for a script that throws).
/// A failure counts `refused` with its text as the cause: atl-diag prints it at the first hit and each power of two.
fn evaluate_reply(r: Result<String, String>) -> String {
    match r {
        Ok(json) => json,
        Err(text) => {
            // one line: atl-diag's line shape
            let one_line = text.replace(['\r', '\n'], " ");
            atl_diag::count(atl_diag::REFUSED, EVALUATE_API, Some(one_line.as_str()));
            "null".to_owned()
        }
    }
}

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_evaluateJavaScript, (env, n, script: Obj, callback: Obj) -> () = (), {
    started(n);
    let script = string(env, script).unwrap_or_default();
    let cb = (!callback.is_null()).then(|| jni_call!(env, NewGlobalRef, callback) as usize);
    let poster = n.poster.clone();
    // the result arrives on the display thread; the callback runs on the WebView's Looper ("made on the UI thread", WebView.java:878; WTC#5)
    n.view.evaluate_javascript(&script, Box::new(move |r| {
        // counted where it arrives, so the failure text reaches the app log even when the app passed no callback
        let value = evaluate_reply(r);
        poster.post(Box::new(move || {
            let Some(cb) = cb else { return };
            let Some(env) = env_now() else { return };
            let s = new_string(env, &value);
            call_void(env, cb as Obj, c"onReceiveValue", c"(Ljava/lang/Object;)V", &[l(s)]);
            raise_uncaught(env);
            delete_local(env, s);
            jni_call!(env, DeleteGlobalRef, cb as Obj);
        }));
    }));
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_stopLoading, (env, n) -> () = (), {
    let _ = env;
    n.shared.mirror.borrow_mut().discard();
    n.view.stop_loading();
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_reload, (env, n) -> () = (), {
    started(n);
    let _ = env;
    sync_proxy(env);
    n.view.reload();
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_canGoBackOrForward, (env, n, steps: i32) -> u8 = 0, {
    let _ = env;
    u8::from(n.shared.mirror.borrow().can_go(steps))
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_goBackOrForward, (env, n, steps: i32) -> () = (), {
    started(n);
    let _ = env;
    sync_proxy(env);
    n.shared.mirror.borrow_mut().go(steps);
    n.view.go_back_or_forward(steps);
});

// the getters read the Mirror (Shared::mirror): the engine's state as of the last event delivered
provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_getUrl, (env, n) -> Obj = NULL, {
    n.shared.mirror.borrow().uri.as_deref().map_or(NULL, |u| new_string(env, u))
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_getTitle, (env, n) -> Obj = NULL, {
    n.shared.mirror.borrow().title.as_deref().map_or(NULL, |t| new_string(env, t))
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_getProgress, (env, n) -> i32 = 0, {
    let _ = env;
    n.shared.mirror.borrow().progress
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_getOriginalUrl, (env, n) -> Obj = NULL, {
    n.shared.mirror.borrow().original_uri.as_deref().map_or(NULL, |u| new_string(env, u))
});

// WebView.onPause: "best-effort ... animations and geolocation", JavaScript not paused. WebKitGTK has no per-view pause (hiding the widget would hide a page Android still shows): isPaused answers, the engine runs on, counted
provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_onPause, (env, n) -> () = (), {
    let _ = env;
    crate::refuse("WebViewProvider.onPause.engine");
    n.paused.set(true);
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_onResume, (env, n) -> () = (), {
    let _ = env;
    n.paused.set(false);
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_isPaused, (env, n) -> u8 = 0, {
    let _ = env;
    u8::from(n.paused.get())
});

// WebView.setBackgroundColor hands the colour to the provider only (WebView.java:3072): the page's background is the one there is
provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_backgroundColor, (env, n, color: i32) -> () = (), {
    let _ = env;
    n.view.set_background_color(color as u32);
});

// not an app setting: the provider's verdict for the web processes' priority (the engine reports it)
provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_coversWindow, (env, n, covers: u8) -> () = (), {
    let _ = env;
    n.view.set_setting(WebSetting::CoversWindow, &SettingValue::Bool(covers != 0));
});

// the carrier is a transient view: the WebView's size and window visibility reach it only through these (add_carrier)
provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_sizeChanged, (env, n, w: i32, h: i32) -> () = (), {
    let c = carrier(env, n);
    if c.is_null() {
        return;
    }
    // View.MeasureSpec.makeMeasureSpec(size, EXACTLY): mode in the top two bits, EXACTLY = 1 << 30
    const EXACTLY: i32 = 1 << 30;
    const SIZE_MASK: i32 = (1 << 30) - 1;
    let spec = |s: i32| jvalue { i: (s & SIZE_MASK) | EXACTLY };
    call_void(env, c, c"measure", c"(II)V", &[spec(w), spec(h)]);
    let i = |v: i32| jvalue { i: v };
    call_void(env, c, c"layout", c"(IIII)V", &[i(0), i(0), i(w), i(h)]);
    delete_local(env, c);
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_windowVisibility, (env, n, visibility: i32) -> () = (), {
    tracing::info!("webview[{}]: window visibility {visibility}", n.shared.id.get());
    let c = carrier(env, n);
    if c.is_null() {
        return;
    }
    call_void(env, c, c"dispatchWindowVisibilityChanged", c"(I)V", &[jvalue { i: visibility }]);
    delete_local(env, c);
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_viewEvent, (env, n, what: Obj, value: i32) -> () = (), {
    tracing::info!("webview[{}]: {} {value}", n.shared.id.get(), string(env, what).unwrap_or_default());
});

/// The divergence of a carrier placed from the UI thread (a software layer on the WebView or an ancestor): the layer's alpha, paint/colour filter and clip do not reach the page, a transform of that
/// layer shows one frame late, `View.draw(Canvas)` captures show a transparent hole. Condition: the GTK-widget carrier (M68); the in-View drawing ideal (WPE) deletes this path.
const SOFTWARE_LAYER: &str = "webview.carrier.software-layer";
/// View.LAYER_TYPE_SOFTWARE.
const LAYER_TYPE_SOFTWARE: i32 = 1;

// every frame (ViewTreeObserver.OnPreDrawListener, registered while attached); never cancels the draw
provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_placeCarrier, (env, n) -> () = (), {
    jni_call!(env, PushLocalFrame, 16);
    place_in_software_layer(env, n);
    jni_call!(env, PopLocalFrame, NULL);
});

/// The product of the scales of `view` and its View ancestors when one of them has a software layer, else None.
/// AOSP: under a software layer every descendant is drawn into the layer's bitmap (View.buildDrawingCache), so no RenderNode of the subtree reaches RenderThread.
fn software_layer_scale(env: Env, view: Obj) -> Option<(f32, f32)> {
    let view_class = jni_call!(env, FindClass, c"android/view/View".as_ptr());
    let (mut sx, mut sy, mut software) = (1.0, 1.0, false);
    let mut v = jni_call!(env, NewLocalRef, view);
    while !v.is_null() && jni_call!(env, IsInstanceOf, v, view_class) != 0 {
        software |= call_int(env, v, c"getLayerType", c"()I", &[]) == LAYER_TYPE_SOFTWARE;
        sx *= call_float(env, v, c"getScaleX", c"()F");
        sy *= call_float(env, v, c"getScaleY", c"()F");
        let p = call_obj(env, v, c"getParent", c"()Landroid/view/ViewParent;", &[]);
        delete_local(env, v);
        v = p;
    }
    delete_local(env, v);
    delete_local(env, view_class);
    software.then_some((sx, sy))
}

/// The carrier's layer is placed by RenderThread's position listener when its RenderNode is drawn (SurfaceView.java:1146-1149); under a software layer nothing places it, so the page never shows
/// (Angry Birds 2's account panel: a Rovio WebView with layer type software). Here the provider places it from the UI thread with what SurfaceView's own software path sets (updateSurface:
/// position in the surface, scale, shown), applied with the window's next frame; only when the placement changed. Counted once per entry into this path ([`SOFTWARE_LAYER`]).
fn place_in_software_layer(env: Env, n: &Native) {
    let c = carrier(env, n);
    if c.is_null() || !call_bool(env, c, c"isHardwareAccelerated", c"()Z", &[]) {
        return; // no carrier, or a software window: SurfaceView places its layer from the UI thread itself (updateSurface)
    }
    let provider = jni_call!(env, NewLocalRef, n.shared.provider.get() as Obj);
    let web_view = object_field(env, provider, c"mWebView", c"Landroid/webkit/WebView;");
    let Some(scale) = software_layer_scale(env, web_view) else {
        if n.software.take().is_some() {
            tracing::info!(
                "webview[{}]: carrier placed by RenderThread again",
                n.shared.id.get()
            );
        }
        return;
    };
    let sc = call_obj(
        env,
        c,
        c"getSurfaceControl",
        c"()Landroid/view/SurfaceControl;",
        &[],
    );
    if sc.is_null() || !call_bool(env, sc, c"isValid", c"()Z", &[]) {
        return; // no layer yet: SurfaceView creates it in its own pre-draw
    }
    let at = jni_call!(env, NewIntArray, 2);
    call_void(env, web_view, c"getLocationInSurface", c"([I)V", &[l(at)]);
    let mut xy = [0i32; 2];
    jni_call!(env, GetIntArrayRegion, at, 0, 2, xy.as_mut_ptr());
    let p = Placement {
        x: xy[0],
        y: xy[1],
        scale,
        shown: call_bool(env, web_view, c"isShown", c"()Z", &[]),
    };
    if pending(env) || n.software.get() == Some(p) {
        return;
    }
    let id = n.shared.id.get();
    if n.software.get().is_none() {
        atl_diag::count(atl_diag::DIVERGENCE, SOFTWARE_LAYER, None);
        tracing::info!("webview[{id}]: carrier placed from the UI thread (software layer)");
    }
    n.software.set(Some(p));
    tracing::debug!(
        "webview[{id}]: carrier at {},{} scale {:?} shown {}",
        p.x,
        p.y,
        p.scale,
        p.shown
    );
    let t = new_object(env, c"android/view/SurfaceControl$Transaction", c"()V", &[]);
    if t.is_null() {
        return;
    }
    let f = |v: f32| jvalue { f: v };
    let _ = call_obj(
        env,
        t,
        c"setPosition",
        c"(Landroid/view/SurfaceControl;FF)Landroid/view/SurfaceControl$Transaction;",
        &[l(sc), f(p.x as f32), f(p.y as f32)],
    );
    let _ = call_obj(
        env,
        t,
        c"setMatrix",
        c"(Landroid/view/SurfaceControl;FFFF)Landroid/view/SurfaceControl$Transaction;",
        &[l(sc), f(scale.0), f(0.0), f(0.0), f(scale.1)],
    );
    let show: &CStr = if p.shown { c"show" } else { c"hide" };
    let _ = call_obj(
        env,
        t,
        show,
        c"(Landroid/view/SurfaceControl;)Landroid/view/SurfaceControl$Transaction;",
        &[l(sc)],
    );
    // with the window's next frame, as SurfaceView.requestUpdateSurfacePositionAndScale (applyTransactionOnVriDraw)
    let root = call_obj(
        env,
        web_view,
        c"getRootSurfaceControl",
        c"()Landroid/view/AttachedSurfaceControl;",
        &[],
    );
    if root.is_null()
        || !call_bool(
            env,
            root,
            c"applyTransactionOnDraw",
            c"(Landroid/view/SurfaceControl$Transaction;)Z",
            &[l(t)],
        )
    {
        call_void(env, t, c"apply", c"()V", &[]);
    }
}

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_setInitialScale, (env, n, percent: i32) -> () = (), {
    let _ = env;
    n.view.set_initial_scale(percent);
});

// ---- CookieManager (webview plan D5): the copy in crate::cookies; one CookieManagerImpl per process ----

static COOKIE_MANAGER: OnceLock<usize> = OnceLock::new();

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_WebViewChromiumFactoryProviderForT_getCookieManager(
    env: Env,
    _this: Obj,
) -> Obj {
    if let Some(&g) = COOKIE_MANAGER.get() {
        return g as Obj;
    }
    crate::cookies::start();
    let obj = new_object(
        env,
        c"com/android/webview/chromium/CookieManagerImpl",
        c"()V",
        &[],
    );
    if obj.is_null() {
        return NULL;
    }
    let global = jni_call!(env, NewGlobalRef, obj) as usize;
    delete_local(env, obj);
    // a racing thread's instance wins, as getStatics
    *COOKIE_MANAGER.get_or_init(|| global) as Obj
}

/// A CookieReply (global ref) as a done callback, called on the thread the engine answers on (the display thread, which is never VM-attached and makes no JNI call: display-thread rule B1).
/// The reply's `post(value)` runs on the caller's Looper, taken here at the call (CookieManager.java: the callback runs on the current thread's Looper); a Looper-less caller's on the main
/// Looper ([`post_to_main`]), where CookieReply's Handler sends it anyway.
fn cookie_reply(env: Env, reply: Obj) -> Box<dyn FnOnce(bool) + Send> {
    let g = (!reply.is_null()).then(|| jni_call!(env, NewGlobalRef, reply) as usize);
    let caller = g.and_then(|_| thread_poster().ok());
    Box::new(move |ok| {
        let Some(g) = g else { return };
        let deliver: Box<dyn FnOnce() + Send> = Box::new(move || {
            let Some(env) = env_now() else {
                tracing::error!("webview: cookie reply on a thread without a JNIEnv: dropped");
                return;
            };
            call_void(env, g as Obj, c"post", c"(Z)V", &[jvalue { z: ok as u8 }]);
            raise_uncaught(env);
            jni_call!(env, DeleteGlobalRef, g as Obj);
        });
        match caller {
            Some(p) => p.post(deliver),
            None => post_to_main(deliver),
        }
    })
}

/// The main Looper's poster, handed over by CookieManagerImpl's constructor from the main thread ([`Java_com_android_webview_chromium_CookieManagerImpl_onMainLooper`]); work posted before
/// that waits here and runs there, in order.
enum MainLooper {
    Waiting(Vec<Box<dyn FnOnce() + Send>>),
    Ready(Poster),
}

static MAIN_LOOPER: Mutex<MainLooper> = Mutex::new(MainLooper::Waiting(Vec::new()));

/// Runs `f` on the main Looper's thread.
fn post_to_main(f: Box<dyn FnOnce() + Send>) {
    match &mut *MAIN_LOOPER.lock().unwrap_or_else(|p| p.into_inner()) {
        MainLooper::Ready(p) => p.post(f),
        MainLooper::Waiting(queue) => queue.push(f),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_onMainLooper(
    _env: Env,
    _class: Obj,
) {
    let Some(poster) = view_poster() else {
        return;
    };
    let waiting = std::mem::replace(
        &mut *MAIN_LOOPER.lock().unwrap_or_else(|p| p.into_inner()),
        MainLooper::Ready(poster),
    );
    if let MainLooper::Waiting(queue) = waiting {
        queue.into_iter().for_each(|f| f());
    }
}

/// The app starts content on `n` before any engine hop: it can no longer take a popup ([`ContentState::start`]). Attachment, settings and interfaces leave it eligible.
fn started(n: &Native) {
    n.shared.content.set(n.shared.content.get().start());
}

/// PopupRequested on the opener's thread: WebChromeClient.onCreateWindow(view, isDialog=false, gesture, resultMsg) with the current client. isDialog: the ordinary-window mapping, not verified
/// against a device. resultMsg: a Message on a Handler of this Looper with a real WebViewTransport (WebViewProviderImpl.newPopupMessage). No client, false, a throw or no message: cancelled
/// once (a throw stays pending for the Looper, as on Android).
fn on_popup_requested(env: Env, shared: &Shared, token: PopupToken, gesture: bool) {
    shared.popup.borrow_mut().offer(token);
    let provider = jni_call!(env, NewLocalRef, shared.provider.get() as Obj);
    if provider.is_null() {
        return; // the app's WebView was collected: its view goes with it
    }
    let chrome = object_field(
        env,
        provider,
        c"mWebChromeClient",
        c"Landroid/webkit/WebChromeClient;",
    );
    let accepted = !chrome.is_null() && {
        let web_view = object_field(env, provider, c"mWebView", c"Landroid/webkit/WebView;");
        let msg = call_obj(
            env,
            provider,
            c"newPopupMessage",
            c"(J)Landroid/os/Message;",
            &[jvalue {
                j: token.raw() as i64,
            }],
        );
        let ok = !msg.is_null()
            && !pending(env)
            && call_bool(
                env,
                chrome,
                c"onCreateWindow",
                c"(Landroid/webkit/WebView;ZZLandroid/os/Message;)Z",
                &[
                    l(web_view),
                    jvalue { z: 0 },
                    jvalue {
                        z: u8::from(gesture),
                    },
                    l(msg),
                ],
            )
            && !pending(env);
        delete_local(env, msg);
        delete_local(env, web_view);
        ok
    };
    delete_local(env, chrome);
    // app code ran: the opener may be destroyed (the engine then dropped the popup with it)
    let n = native(env, provider);
    delete_local(env, provider);
    let effect = shared.popup.borrow_mut().answered(token, accepted);
    if let (Effect::Cancel(t, why), Some(n)) = (effect, n) {
        tracing::info!("webview[{}]: popup {why}", shared.id.get());
        n.view.cancel_popup(t);
    }
}

/// PopupClosed on an adopted popup's thread: WebChromeClient.onCloseWindow with the current client, once; removing the view is the app's.
/// The provider tells the app (WebViewClient.onRenderProcessGone; an app that does not handle it is ended there).
fn on_render_process_gone(env: Env, shared: &Shared, crashed: bool) {
    let provider = jni_call!(env, NewLocalRef, shared.provider.get() as Obj);
    if provider.is_null() {
        return;
    }
    call_void(
        env,
        provider,
        c"renderProcessGone",
        c"(Z)V",
        &[jvalue {
            z: u8::from(crashed),
        }],
    );
    raise_uncaught(env);
    delete_local(env, provider);
}

fn on_popup_closed(env: Env, shared: &Shared) {
    if !shared.close.borrow_mut().close(shared.content.get()) {
        return;
    }
    let provider = jni_call!(env, NewLocalRef, shared.provider.get() as Obj);
    if provider.is_null() {
        return;
    }
    let chrome = object_field(
        env,
        provider,
        c"mWebChromeClient",
        c"Landroid/webkit/WebChromeClient;",
    );
    if !chrome.is_null() {
        let web_view = object_field(env, provider, c"mWebView", c"Landroid/webkit/WebView;");
        call_void(
            env,
            chrome,
            c"onCloseWindow",
            c"(Landroid/webkit/WebView;)V",
            &[l(web_view)],
        );
        delete_local(env, web_view);
    }
    delete_local(env, chrome);
    delete_local(env, provider);
}

/// What `transport.getWebView()` names, judged on the opener's thread; the native only for a live target of this provider and thread.
fn popup_target<'a>(env: Env, target: Obj, opener: Obj) -> (Target, Option<&'a Native>) {
    if target.is_null() {
        return (Target::Null, None);
    }
    if jni_call!(env, IsSameObject, target, opener) != 0 {
        return (Target::SelfView, None);
    }
    let provider = call_obj(
        env,
        target,
        c"getWebViewProvider",
        c"()Landroid/webkit/WebViewProvider;",
        &[],
    );
    let class = jni_call!(
        env,
        FindClass,
        c"com/android/webview/chromium/WebViewProviderImpl".as_ptr()
    );
    let ours = !provider.is_null()
        && !class.is_null()
        && jni_call!(env, IsInstanceOf, provider, class) != 0;
    delete_local(env, class);
    if !ours {
        delete_local(env, provider);
        return (Target::OtherProvider, None);
    }
    let n = native(env, provider);
    delete_local(env, provider);
    match n {
        None => (Target::Destroyed, None),
        Some(d) if !d.shared.is_current() => (Target::WrongLooper, None),
        Some(d) => (Target::Live(d.shared.content.get()), Some(d)),
    }
}

/// The popup message's Handler (WebViewProviderImpl.newPopupMessage) on the opener's Looper: `transport` is the one onCreateWindow got; its WebView is checked now and the popup adopted into
/// it or cancelled by name. A token no longer pending (declined, cancelled, adopted, newer) does nothing.
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_WebViewProviderImpl_completePopup(
    env: Env,
    this: Obj,
    token: i64,
    transport: Obj,
) {
    let Some(n) = native(env, this) else { return };
    let Some(token) = PopupToken::of_raw(token as u64) else {
        return;
    };
    if !n.shared.is_current() || transport.is_null() {
        return;
    }
    let target = call_obj(
        env,
        transport,
        c"getWebView",
        c"()Landroid/webkit/WebView;",
        &[],
    );
    let me = object_field(env, this, c"mWebView", c"Landroid/webkit/WebView;");
    let (t, dest) = popup_target(env, target, me);
    delete_local(env, target);
    delete_local(env, me);
    let effect = n.shared.popup.borrow_mut().message(token, t);
    match (effect, dest) {
        (Effect::Adopt(token), Some(dest)) => {
            dest.shared.content.set(ContentState::AdoptionQueued);
            let (opener, child, poster) = (
                Arc::clone(&n.shared),
                Arc::clone(&dest.shared),
                n.poster.clone(),
            );
            n.view.adopt_popup(
                token,
                &dest.view,
                Box::new(move |ok| {
                    poster.post(Box::new(move || {
                        opener.popup.borrow_mut().completed(token);
                        child.content.set(child.content.get().adopted(ok));
                        if !ok {
                            tracing::warn!(
                                "webview[{}]: popup adoption failed in the engine",
                                child.id.get()
                            );
                        }
                    }))
                }),
            );
        }
        (Effect::Cancel(t, why), _) => {
            tracing::info!("webview[{}]: popup {why}", n.shared.id.get());
            n.view.cancel_popup(t);
        }
        _ => {}
    }
}

/// The provider of `web_view` (WebView.getWebViewProvider), as its native view.
fn web_view_native<'a>(env: Env, web_view: Obj) -> Option<&'a Native> {
    if web_view.is_null() {
        return None;
    }
    let p = call_obj(
        env,
        web_view,
        c"getWebViewProvider",
        c"()Landroid/webkit/WebViewProvider;",
        &[],
    );
    let n = (!p.is_null()).then(|| native(env, p)).flatten();
    delete_local(env, p);
    n
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_setAcceptCookie(
    _env: Env,
    _this: Obj,
    accept: u8,
) {
    crate::cookies::set_accept(accept != 0);
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_acceptCookie(
    _env: Env,
    _this: Obj,
) -> u8 {
    crate::cookies::accept() as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_setAcceptThirdPartyCookies(
    env: Env,
    _this: Obj,
    web_view: Obj,
    accept: u8,
) {
    if let Some(n) = web_view_native(env, web_view) {
        n.set_third_party(accept != 0);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_acceptThirdPartyCookies(
    env: Env,
    _this: Obj,
    web_view: Obj,
) -> u8 {
    web_view_native(env, web_view).is_some_and(|n| n.third_party.load(Ordering::Acquire)) as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_setCookieNative(
    env: Env,
    _class: Obj,
    url: Obj,
    value: Obj,
    reply: Obj,
) {
    let done = cookie_reply(env, reply);
    match (string(env, url), string(env, value)) {
        (Some(u), Some(v)) => crate::cookies::set(&u, &v, done),
        _ => done(false),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_getCookie(
    env: Env,
    _this: Obj,
    url: Obj,
) -> Obj {
    string(env, url)
        .and_then(|u| crate::cookies::get(&u))
        .map_or(NULL, |c| new_string(env, &c))
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_removeNative(
    env: Env,
    _class: Obj,
    all: u8,
    reply: Obj,
) {
    crate::cookies::remove(all != 0, cookie_reply(env, reply));
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_hasCookies(
    _env: Env,
    _this: Obj,
) -> u8 {
    crate::cookies::any() as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_removeExpiredCookie(
    _env: Env,
    _this: Obj,
) {
    crate::cookies::remove_expired();
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_allowFileSchemeCookiesImpl(
    _env: Env,
    _this: Obj,
) -> u8 {
    crate::cookies::file_scheme() as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_com_android_webview_chromium_CookieManagerImpl_setAcceptFileSchemeCookiesImpl(
    _env: Env,
    _this: Obj,
    accept: u8,
) {
    crate::cookies::set_file_scheme(accept != 0);
}

// ---- input (webview plan S2.2 amended, hold-and-replay) ----

/// MotionEvent.ACTION_* (MotionEvent.java).
mod action {
    pub const DOWN: i32 = 0;
    pub const UP: i32 = 1;
    pub const MOVE: i32 = 2;
    pub const CANCEL: i32 = 3;
    pub const POINTER_DOWN: i32 = 5;
    pub const POINTER_UP: i32 = 6;
    pub const SCROLL: i32 = 8;
}

/// The divergence a Cancel can leave (WebEvent::PressNotCancelled): the page got the press, Android cancelled the gesture (a parent intercepted), and the page is told of no cancel (webview plan S2.2: no toolkit API sends one).
const INTERCEPT_NO_CANCEL: &str = "webview.input.intercept-no-cancel";

/// Claims `claim` at `ev`'s own time (`getEventTimeNanos`: the CLOCK_MONOTONIC stamp the toolkit event was published with).
fn claim(env: Env, n: &Native, claim: InputClaim, ev: Obj) -> ClaimReply {
    let t = call_long(env, ev, c"getEventTimeNanos", c"()J");
    n.view.claim_input(claim, t)
}

/// `touchEvent`'s answer: 0 = consumed (Chromium consumes every touch it is given, AwContents.onTouchEvent); 1 = consumed, and the press was a mouse button's, so the Java side focuses
/// an unfocused WebView (Chromium RenderWidgetHostViewAndroid mouse-down focus, on for WebView; touch ACTION_DOWN focus is disabled for WebView in aw_field_trials.cc).
const TOUCH_FOCUS: i32 = 1;

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_touchEvent, (env, n, ev: Obj) -> i32 = 0, {
    let c = match call_int(env, ev, c"getActionMasked", c"()I", &[]) {
        action::DOWN => InputClaim::Down,
        action::UP => InputClaim::Up,
        action::CANCEL => InputClaim::Cancel,
        action::MOVE | action::POINTER_DOWN | action::POINTER_UP => InputClaim::Move,
        _ => InputClaim::Move,
    };
    if claim(env, n, c, ev).mouse_press { TOUCH_FOCUS } else { 0 }
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_onHoverEvent, (env, n, ev: Obj) -> u8 = 0, {
    claim(env, n, InputClaim::Hover, ev);
    1
});

// a scroll is the page's; any other generic motion (a joystick) goes on as View's
provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_onGenericMotionEvent, (env, n, ev: Obj) -> u8 = 0, {
    if call_int(env, ev, c"getActionMasked", c"()I", &[]) == action::SCROLL {
        claim(env, n, InputClaim::Move, ev);
        return 1;
    }
    super_bool(env, n, c"super_onGenericMotionEvent", c"(Landroid/view/MotionEvent;)Z", ev)
});

// a system key (BACK, HOME, volume: KeyEvent.isSystem), or one WebViewClient.shouldOverrideKeyEvent takes, goes on to the framework as View's, as Chromium leaves it; any other is the page's, claimed
// (WebViewClient.java: "Except system keys, WebView always consumes the keys in the normal flow"); one the page leaves unhandled comes back later as WebEvent::UnhandledKey
provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_dispatchKeyEvent, (env, n, ev: Obj) -> u8 = 0, {
    if call_bool(env, ev, c"isSystem", c"()Z", &[]) || should_override_key(env, &n.shared, ev) {
        return super_bool(env, n, c"super_dispatchKeyEvent", c"(Landroid/view/KeyEvent;)Z", ev);
    }
    claim(env, n, InputClaim::Key, ev);
    keep_key(env, &n.shared, ev);
    1
});

/// The provider's WebView and its WebViewClient (a default `WebViewClient` when the app set none: Chromium's adapter uses a null-object client the same way), as local refs; None once the WebView was collected.
fn view_and_client(env: Env, shared: &Shared) -> Option<(Obj, Obj)> {
    let provider = jni_call!(env, NewLocalRef, shared.provider.get() as Obj);
    if provider.is_null() {
        return None;
    }
    let web_view = object_field(env, provider, c"mWebView", c"Landroid/webkit/WebView;");
    let mut client = object_field(
        env,
        provider,
        c"mWebViewClient",
        c"Landroid/webkit/WebViewClient;",
    );
    delete_local(env, provider);
    if client.is_null() {
        client = new_object(env, c"android/webkit/WebViewClient", c"()V", &[]);
    }
    if client.is_null() || web_view.is_null() {
        for o in [web_view, client] {
            delete_local(env, o);
        }
        return None;
    }
    Some((web_view, client))
}

/// WebViewClient.shouldOverrideKeyEvent(view, ev): the app takes the key from the page.
fn should_override_key(env: Env, shared: &Shared, ev: Obj) -> bool {
    let Some((web_view, client)) = view_and_client(env, shared) else {
        return false;
    };
    let r = call_bool(
        env,
        client,
        c"shouldOverrideKeyEvent",
        c"(Landroid/webkit/WebView;Landroid/view/KeyEvent;)Z",
        &[l(web_view), l(ev)],
    );
    raise_uncaught(env);
    for o in [web_view, client] {
        delete_local(env, o);
    }
    r
}

/// Keeps a copy of claimed key `ev` (the framework recycles the original after dispatch) for its unhandled report; a release whose press was already reported unhandled is reported now.
fn keep_key(env: Env, shared: &Shared, ev: Obj) {
    let t = call_long(env, ev, c"getEventTimeNanos", c"()J");
    let action = call_int(env, ev, c"getAction", c"()I", &[]);
    let code = call_int(env, ev, c"getKeyCode", c"()I", &[]);
    let copy = new_object(
        env,
        c"android/view/KeyEvent",
        c"(Landroid/view/KeyEvent;)V",
        &[l(ev)],
    );
    if copy.is_null() {
        raise_uncaught(env);
        return;
    }
    let global = jni_call!(env, NewGlobalRef, copy) as usize;
    delete_local(env, copy);
    let pressed_unhandled = action == KEY_ACTION_UP && {
        let mut p = shared.unhandled_presses.borrow_mut();
        let found = p.iter().position(|c| *c == code).map(|i| p.remove(i));
        found.is_some()
    };
    if pressed_unhandled {
        report_unhandled(env, shared, global);
        return;
    }
    let evicted = {
        let mut keys = shared.keys.borrow_mut();
        let evicted = (keys.len() == KEPT_KEYS)
            .then(|| keys.pop_front())
            .flatten();
        keys.push_back((t, global, action, code));
        evicted
    };
    if let Some((_, g, ..)) = evicted {
        jni_call!(env, DeleteGlobalRef, g as Obj);
    }
}

/// The page left the press stamped `t` unhandled (WebEvent::UnhandledKey): it goes to the app, then its release (claimed already, or when it comes). WebKitGTK reports presses only; the release follows
/// its press's verdict, so SyntheticKeyboardHandler gets the pair a fallback needs (a back press acts on the up). A page that handled the press (an Esc handler) has neither reported.
fn on_unhandled_key(env: Env, shared: &Shared, t: i64) {
    let press = {
        let mut keys = shared.keys.borrow_mut();
        keys.iter()
            .position(|(s, _, a, _)| *s == t && *a == KEY_ACTION_DOWN)
            .and_then(|i| keys.remove(i))
    };
    let Some((_, global, _, code)) = press else {
        tracing::warn!("webview: unhandled key {t}: no kept press with that stamp");
        return;
    };
    report_unhandled(env, shared, global);
    // `>=`: the toolkit's clock is ms, so a quick release can carry its press's very stamp
    let release = {
        let mut keys = shared.keys.borrow_mut();
        keys.iter()
            .position(|(s, _, a, c)| *s >= t && *a == KEY_ACTION_UP && *c == code)
            .and_then(|i| keys.remove(i))
    };
    match release {
        Some((_, g, ..)) => report_unhandled(env, shared, g),
        None => {
            let mut p = shared.unhandled_presses.borrow_mut();
            if !p.contains(&code) {
                p.push(code);
            }
        }
    }
}

/// WebViewClient.onUnhandledKeyEvent(view, key) with the kept copy `global` (released after: the framework queue holds its own reference). Its default re-dispatches through
/// ViewRootImpl.dispatchUnhandledInputEvent -> SyntheticKeyboardHandler, which sends the key map's fallback (Esc -> BACK with the desktop's esc-back map).
fn report_unhandled(env: Env, shared: &Shared, global: usize) {
    let key = global as Obj;
    if let Some((web_view, client)) = view_and_client(env, shared) {
        let code = call_int(env, key, c"getKeyCode", c"()I", &[]);
        let action = call_int(env, key, c"getAction", c"()I", &[]);
        tracing::info!("webview: unhandled key code={code} action={action} -> onUnhandledKeyEvent");
        call_void(
            env,
            client,
            c"onUnhandledKeyEvent",
            c"(Landroid/webkit/WebView;Landroid/view/KeyEvent;)V",
            &[l(web_view), l(key)],
        );
        raise_uncaught(env);
        for o in [web_view, client] {
            delete_local(env, o);
        }
    }
    jni_call!(env, DeleteGlobalRef, key);
}

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_onFocusChanged, (env, n, focused: u8, _direction: i32, _previous: Obj) -> () = (), {
    let _ = env;
    n.view.set_focused(focused != 0);
});

/// `WebView.PrivateAccess.<name>(ev)` of the provider's WebView (View's own answer).
fn super_bool(env: Env, n: &Native, name: &CStr, sig: &CStr, ev: Obj) -> u8 {
    let provider = jni_call!(env, NewLocalRef, n.shared.provider.get() as Obj);
    let access = object_field(
        env,
        provider,
        c"mWebViewPrivate",
        c"Landroid/webkit/WebView$PrivateAccess;",
    );
    let r = !access.is_null() && call_bool(env, access, name, sig, &[l(ev)]);
    delete_local(env, access);
    delete_local(env, provider);
    r as u8
}

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_addJavascriptInterface, (env, n, object: Obj, name: Obj) -> () = (), {
    // WebView.addJavascriptInterface's own null checks are the caller's; a null name or object adds nothing
    if let Some(name) = string(env, name) && !object.is_null() {
        add_interface(env, n, object, &name);
    }
});

provider_native!(Java_com_android_webview_chromium_WebViewProviderImpl_removeJavascriptInterface, (env, n, name: Obj) -> () = (), {
    let Some(name) = string(env, name) else { return };
    let removed = {
        let mut list = interfaces(&n.shared.interfaces);
        let removed = list.iter().position(|(nm, ..)| *nm == name).map(|i| list.remove(i));
        // under the lock ([`Interfaces`])
        if let Some((_, g, _)) = &removed {
            jni_call!(env, DeleteGlobalRef, *g as Obj);
        }
        removed.is_some()
    };
    if removed {
        refresh_scripts(n);
    }
});

// ---- WebSettingsImpl ----

macro_rules! settings_native {
    ($sym:ident, ($env:ident, $n:ident $(, $p:ident: $t:ty)*) -> $ret:ty = $default:expr, $body:block) => {
        #[allow(clippy::unused_unit)] // as provider_native
        #[unsafe(no_mangle)]
        pub extern "C" fn $sym($env: Env, this: Obj $(, $p: $t)*) -> $ret {
            let Some($n) = settings_native($env, this) else { return $default };
            $body
        }
    };
}

// ---- WebSettingsImpl: each property is one row of the table in settings.rs. A setter stores the value and pushes the engine's; a getter returns the stored value. ----

/// A flag property's setter and getter.
macro_rules! flag_setting {
    ($set:ident, $get:ident, $which:ident) => {
        flag_set!($set, $which);
        settings_native!($get, (env, n) -> u8 = 0, {
            let _ = env;
            n.flag(Setting::$which) as u8
        });
    };
}

/// A flag property's setter alone.
macro_rules! flag_set {
    ($set:ident, $which:ident) => {
        settings_native!($set, (env, n, on: u8) -> () = (), {
            let _ = env;
            n.put(Setting::$which, SettingValue::Bool(on != 0));
        });
    };
}

/// An int property's setter and getter.
macro_rules! int_setting {
    ($set:ident, $get:ident, $which:ident) => {
        int_set!($set, $which);
        settings_native!($get, (env, n) -> i32 = 0, {
            let _ = env;
            n.int(Setting::$which)
        });
    };
}

/// An int property's setter alone.
macro_rules! int_set {
    ($set:ident, $which:ident) => {
        settings_native!($set, (env, n, v: i32) -> () = (), {
            let _ = env;
            n.put(Setting::$which, SettingValue::Int(v));
        });
    };
}

/// A text property's setter and getter.
macro_rules! text_setting {
    ($set:ident, $get:ident, $which:ident) => {
        settings_native!($set, (env, n, v: Obj) -> () = (), {
            n.put(Setting::$which, SettingValue::Str(string(env, v).unwrap_or_default()));
        });
        text_get!($get, $which);
    };
}

/// A text property's getter.
macro_rules! text_get {
    ($get:ident, $which:ident) => {
        settings_native!($get, (env, n) -> Obj = NULL, {
            new_string(env, &n.text(Setting::$which))
        });
    };
}

flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setJavaScriptEnabled,
    Java_com_android_webview_chromium_WebSettingsImpl_getJavaScriptEnabled,
    JavaScriptEnabled
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setDomStorageEnabled,
    Java_com_android_webview_chromium_WebSettingsImpl_getDomStorageEnabled,
    DomStorageEnabled
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setNavDump,
    Java_com_android_webview_chromium_WebSettingsImpl_getNavDump,
    NavDump
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setSupportZoom,
    Java_com_android_webview_chromium_WebSettingsImpl_supportZoom,
    SupportZoom
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setMediaPlaybackRequiresUserGesture,
    Java_com_android_webview_chromium_WebSettingsImpl_getMediaPlaybackRequiresUserGesture,
    MediaPlaybackRequiresUserGesture
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setBuiltInZoomControls,
    Java_com_android_webview_chromium_WebSettingsImpl_getBuiltInZoomControls,
    BuiltInZoomControls
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setDisplayZoomControls,
    Java_com_android_webview_chromium_WebSettingsImpl_getDisplayZoomControls,
    DisplayZoomControls
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setAllowFileAccess,
    Java_com_android_webview_chromium_WebSettingsImpl_getAllowFileAccess,
    AllowFileAccess
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setAllowContentAccess,
    Java_com_android_webview_chromium_WebSettingsImpl_getAllowContentAccess,
    AllowContentAccess
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setLoadWithOverviewMode,
    Java_com_android_webview_chromium_WebSettingsImpl_getLoadWithOverviewMode,
    LoadWithOverviewMode
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setEnableSmoothTransition,
    Java_com_android_webview_chromium_WebSettingsImpl_enableSmoothTransition,
    EnableSmoothTransition
);
flag_setting!(Java_com_android_webview_chromium_WebSettingsImpl_setUseWebViewBackgroundForOverscrollBackground, Java_com_android_webview_chromium_WebSettingsImpl_getUseWebViewBackgroundForOverscrollBackground, UseWebViewBackgroundForOverscrollBackground);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setSaveFormData,
    Java_com_android_webview_chromium_WebSettingsImpl_getSaveFormData,
    SaveFormData
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setSavePassword,
    Java_com_android_webview_chromium_WebSettingsImpl_getSavePassword,
    SavePassword
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setLightTouchEnabled,
    Java_com_android_webview_chromium_WebSettingsImpl_getLightTouchEnabled,
    LightTouchEnabled
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setUseWideViewPort,
    Java_com_android_webview_chromium_WebSettingsImpl_getUseWideViewPort,
    UseWideViewPort
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setSupportMultipleWindows,
    Java_com_android_webview_chromium_WebSettingsImpl_supportMultipleWindows,
    SupportMultipleWindows
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setBlockNetworkImage,
    Java_com_android_webview_chromium_WebSettingsImpl_getBlockNetworkImage,
    BlockNetworkImage
);
settings_native!(Java_com_android_webview_chromium_WebSettingsImpl_setAcceptThirdPartyCookies, (env, n, accept: u8) -> () = (), {
    let _ = env;
    n.set_third_party(accept != 0);
});
settings_native!(Java_com_android_webview_chromium_WebSettingsImpl_getAcceptThirdPartyCookies, (env, n) -> u8 = 0, {
    let _ = env;
    n.third_party.load(Ordering::Acquire) as u8
});
settings_native!(Java_com_android_webview_chromium_WebSettingsImpl_setBlockNetworkLoads, (env, n, block: u8) -> () = (), {
    // WebSettings.java:1019-1021: false needs the INTERNET permission
    if block == 0 && !lock_settings(&n.settings).internet() {
        return throw(env, c"java/lang/SecurityException", "setBlockNetworkLoads(false) needs android.permission.INTERNET");
    }
    n.put(Setting::BlockNetworkLoads, SettingValue::Bool(block != 0));
});
settings_native!(Java_com_android_webview_chromium_WebSettingsImpl_getBlockNetworkLoads, (env, n) -> u8 = 0, {
    let _ = env;
    n.flag(Setting::BlockNetworkLoads) as u8
});
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setAllowUniversalAccessFromFileURLs,
    Java_com_android_webview_chromium_WebSettingsImpl_getAllowUniversalAccessFromFileURLs,
    AllowUniversalAccessFromFileUrls
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setAllowFileAccessFromFileURLs,
    Java_com_android_webview_chromium_WebSettingsImpl_getAllowFileAccessFromFileURLs,
    AllowFileAccessFromFileUrls
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setPluginsEnabled,
    Java_com_android_webview_chromium_WebSettingsImpl_getPluginsEnabled,
    PluginsEnabled
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setDatabaseEnabled,
    Java_com_android_webview_chromium_WebSettingsImpl_getDatabaseEnabled,
    DatabaseEnabled
);
flag_set!(
    Java_com_android_webview_chromium_WebSettingsImpl_setGeolocationEnabled,
    GeolocationEnabled
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setJavaScriptCanOpenWindowsAutomatically,
    Java_com_android_webview_chromium_WebSettingsImpl_getJavaScriptCanOpenWindowsAutomatically,
    JavaScriptCanOpenWindowsAutomatically
);
flag_set!(
    Java_com_android_webview_chromium_WebSettingsImpl_setNeedInitialFocus,
    NeedInitialFocus
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setOffscreenPreRaster,
    Java_com_android_webview_chromium_WebSettingsImpl_getOffscreenPreRaster,
    OffscreenPreRaster
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setSafeBrowsingEnabled,
    Java_com_android_webview_chromium_WebSettingsImpl_getSafeBrowsingEnabled,
    SafeBrowsingEnabled
);
flag_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setLoadsImagesAutomatically,
    Java_com_android_webview_chromium_WebSettingsImpl_getLoadsImagesAutomatically,
    LoadsImagesAutomatically
);
flag_setting!(Java_com_android_webview_chromium_WebSettingsImpl_setVideoOverlayForEmbeddedEncryptedVideoEnabled, Java_com_android_webview_chromium_WebSettingsImpl_getVideoOverlayForEmbeddedEncryptedVideoEnabled, VideoOverlayForEmbeddedEncryptedVideoEnabled);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setTextZoom,
    Java_com_android_webview_chromium_WebSettingsImpl_getTextZoom,
    TextZoom
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setUserAgent,
    Java_com_android_webview_chromium_WebSettingsImpl_getUserAgent,
    UserAgentCode
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setMinimumFontSize,
    Java_com_android_webview_chromium_WebSettingsImpl_getMinimumFontSize,
    MinimumFontSize
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setMinimumLogicalFontSize,
    Java_com_android_webview_chromium_WebSettingsImpl_getMinimumLogicalFontSize,
    MinimumLogicalFontSize
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setDefaultFontSize,
    Java_com_android_webview_chromium_WebSettingsImpl_getDefaultFontSize,
    DefaultFontSize
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setDefaultFixedFontSize,
    Java_com_android_webview_chromium_WebSettingsImpl_getDefaultFixedFontSize,
    DefaultFixedFontSize
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setCacheMode,
    Java_com_android_webview_chromium_WebSettingsImpl_getCacheMode,
    CacheMode
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setMixedContentMode,
    Java_com_android_webview_chromium_WebSettingsImpl_getMixedContentMode,
    MixedContentMode
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setDisabledActionModeMenuItems,
    Java_com_android_webview_chromium_WebSettingsImpl_getDisabledActionModeMenuItems,
    DisabledActionModeMenuItems
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setDefaultZoomValue,
    Java_com_android_webview_chromium_WebSettingsImpl_getDefaultZoomValue,
    DefaultZoom
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setLayoutAlgorithmValue,
    Java_com_android_webview_chromium_WebSettingsImpl_getLayoutAlgorithmValue,
    LayoutAlgorithm
);
int_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setPluginStateValue,
    Java_com_android_webview_chromium_WebSettingsImpl_getPluginStateValue,
    PluginState
);
int_set!(
    Java_com_android_webview_chromium_WebSettingsImpl_setRenderPriorityValue,
    RenderPriority
);
text_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setStandardFontFamily,
    Java_com_android_webview_chromium_WebSettingsImpl_getStandardFontFamily,
    StandardFontFamily
);
text_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setFixedFontFamily,
    Java_com_android_webview_chromium_WebSettingsImpl_getFixedFontFamily,
    FixedFontFamily
);
text_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setSansSerifFontFamily,
    Java_com_android_webview_chromium_WebSettingsImpl_getSansSerifFontFamily,
    SansSerifFontFamily
);
text_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setSerifFontFamily,
    Java_com_android_webview_chromium_WebSettingsImpl_getSerifFontFamily,
    SerifFontFamily
);
text_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setCursiveFontFamily,
    Java_com_android_webview_chromium_WebSettingsImpl_getCursiveFontFamily,
    CursiveFontFamily
);
text_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setFantasyFontFamily,
    Java_com_android_webview_chromium_WebSettingsImpl_getFantasyFontFamily,
    FantasyFontFamily
);
text_get!(
    Java_com_android_webview_chromium_WebSettingsImpl_getDatabasePath,
    DatabasePath
);
text_setting!(
    Java_com_android_webview_chromium_WebSettingsImpl_setDefaultTextEncodingName,
    Java_com_android_webview_chromium_WebSettingsImpl_getDefaultTextEncodingName,
    DefaultTextEncodingName
);

settings_native!(Java_com_android_webview_chromium_WebSettingsImpl_setUserAgentString, (env, n, ua: Obj) -> () = (), {
    // null or empty restores the default: the device's user agent (WebSettings.java:1416-1419)
    let text = string(env, ua)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| lock_settings(&n.settings).default_text(Setting::UserAgentString));
    n.put(Setting::UserAgentString, SettingValue::Str(text));
});

text_get!(
    Java_com_android_webview_chromium_WebSettingsImpl_getUserAgentString,
    UserAgentString
);

#[cfg(test)]
mod tests {
    use super::{LoadError, Mirror, error_code};

    /// Each kind crosses the module's ABI as its number and reaches the app as WebViewClient's code.
    #[test]
    fn a_load_error_reaches_the_app_as_its_code() {
        for (kind, code) in [
            (LoadError::HostLookup, -2),
            (LoadError::Network, -6),
            (LoadError::Timeout, -8),
            (LoadError::UnsupportedScheme, -10),
            (LoadError::NotFound, -14),
            (LoadError::Other, -1),
        ] {
            assert_eq!(error_code(LoadError::of(kind as u32)), code, "{kind:?}");
        }
    }

    /// WebView.canGoBackOrForward(steps): "whether the page can go back or forward in the history by the given number of steps" -- an entry exists that far (negative = back).
    #[test]
    fn can_go_counts_entries_each_way() {
        let m = Mirror {
            back: 2,
            forward: 1,
            ..Mirror::default()
        };
        assert!(m.can_go(-1) && m.can_go(-2) && m.can_go(1));
        assert!(!m.can_go(-3) && !m.can_go(2));
        assert!(!Mirror::default().can_go(-1));
    }

    /// A history step answers from the step at once, as Chromium's NavigationControllerImpl does: GetCurrentEntryIndex returns `pending_entry_index_` when set (GoToIndex sets it) and
    /// CanGoToOffset judges `GetCurrentEntryIndex() + offset`. A late location still showing the pre-step counts does not undo it; the engine's moved counts end the pending step.
    #[test]
    fn a_history_step_answers_before_the_engine_reports_it() {
        let mut m = Mirror {
            back: 1,
            ..Mirror::default()
        };
        m.go(-1);
        assert!(!m.can_go(-1) && m.can_go(1));
        m.location(Some("a".into()), None, 1, 0);
        assert!(
            !m.can_go(-1) && m.can_go(1),
            "stale location undid the step"
        );
        assert_eq!(m.uri.as_deref(), Some("a"));
        m.location(Some("b".into()), None, 0, 1);
        m.location(Some("c".into()), None, 1, 0);
        assert!(m.can_go(-1), "a committed step ends the pending one");
    }

    /// A pending step the engine never commits (stopLoading, a new load) is discarded: the committed counts return (Chromium DiscardPendingEntry resets `pending_entry_index_`).
    #[test]
    fn a_discarded_step_restores_the_committed_counts() {
        let mut m = Mirror {
            back: 1,
            ..Mirror::default()
        };
        m.go(-1);
        m.discard();
        assert!(m.can_go(-1) && !m.can_go(1));
        m.go(5);
        assert!(m.can_go(-1), "an impossible step changes nothing");
    }

    /// WebSettings from several threads at once (AwSettings: any thread): every store is pushed to the engine in the order stored, so after the race the engine's last value is the stored one.
    #[test]
    fn settings_from_any_thread_reach_the_engine_in_store_order() {
        use super::{SettingValue, lock_settings, put_setting};
        use crate::settings::{AppDefaults, Setting, Settings};
        use std::sync::Mutex;
        let settings = Mutex::new(Settings::new(AppDefaults {
            target_sdk: 36,
            internet: true,
            user_agent: String::new(),
        }));
        assert!(Setting::JavaScriptEnabled.engine().is_some());
        let pushed = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for t in 0..4 {
                let (settings, pushed) = (&settings, &pushed);
                s.spawn(move || {
                    for i in 0..500 {
                        let on = (i + t) % 2 == 0;
                        put_setting(
                            settings,
                            Setting::JavaScriptEnabled,
                            SettingValue::Bool(on),
                            |_, v| {
                                pushed
                                    .lock()
                                    .unwrap()
                                    .push(matches!(v, SettingValue::Bool(true)))
                            },
                        );
                        let _ = lock_settings(settings).flag(Setting::JavaScriptEnabled);
                    }
                });
            }
        });
        let pushed = pushed.into_inner().unwrap();
        assert_eq!(pushed.len(), 2000);
        assert_eq!(
            *pushed.last().unwrap(),
            lock_settings(&settings).flag(Setting::JavaScriptEnabled)
        );
    }

    /// The provider's own load names its URL at once, before the engine reports it.
    #[test]
    fn seed_names_the_requested_url() {
        let mut m = Mirror::default();
        m.seed("data:text/html;base64,cA==");
        assert_eq!(m.uri.as_deref(), Some("data:text/html;base64,cA=="));
    }

    /// A failed evaluateJavascript hands the app "null" (Chromium's value for a script that throws) and counts `refused` once; a result passes through as its JSON.
    #[test]
    fn failed_evaluate_reads_null_and_is_counted() {
        let refused = || {
            atl_diag::counts()
                .iter()
                .find(|(o, a, _)| o == atl_diag::REFUSED && a == super::EVALUATE_API)
                .map_or(0, |(_, _, n)| *n)
        };
        let before = refused();
        assert_eq!(super::evaluate_reply(Ok("1.5".to_owned())), "1.5");
        assert_eq!(refused(), before);
        assert_eq!(
            super::evaluate_reply(Err("ReferenceError: window is not defined".to_owned())),
            "null"
        );
        assert_eq!(refused(), before + 1);
    }
}
