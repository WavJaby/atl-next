// SPDX-License-Identifier: AGPL-3.0-or-later
// Driver of `xtask test parcel` on host ART (framework.jar on the boot classpath): for each M2 parcelable, Java's own writeToParcel bytes go through atl-parcelables' codec (libatl_parcel_truth.so:
// decode, every byte consumed, re-encode) and must come back byte-equal; Java's createFromParcel must then read the Rust bytes and write the same bytes again. Never shipped.
// Field values are distinct from the defaults, so a codec that drops, swaps or misreads a field changes the bytes. Output: `pt pass|fail <case> <detail>` lines; exit 0 = all passed.
// Bundles and Intent extras that carry objects go through Java's own Parcels (roundTripParcel: the codec reads and writes the Parcel's data and object table): a binder must come out usable, a descriptor must be reported as Java reports it.
// Self-tests (must fail as stated, else `pt fail`): a corrupted Rust encoding is caught by the comparison, a wrong codec by the consumption check, an Intent with ClipData and a Bundle with a bad mHasIntent by their refusals (each refusal is also a line on stderr, which xtask checks).

import android.app.ActivityManager;
import android.app.ApplicationErrorReport;
import android.app.ContentProviderHolder;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationChannelGroup;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.SyncNotedAppOp;
import android.app.AppOpsManager;
import android.app.ResultInfo;
import android.content.IIntentSender;
import android.app.servertransaction.ActivityConfigurationChangeItem;
import android.app.servertransaction.ActivityLifecycleItem;
import android.app.servertransaction.ActivityRelaunchItem;
import android.app.servertransaction.ActivityResultItem;
import android.app.servertransaction.ClientTransaction;
import android.app.servertransaction.ClientTransactionItem;
import android.app.servertransaction.DestroyActivityItem;
import android.app.servertransaction.LaunchActivityItem;
import android.app.servertransaction.PauseActivityItem;
import android.app.servertransaction.ResumeActivityItem;
import android.app.servertransaction.StartActivityItem;
import android.app.servertransaction.StopActivityItem;
import android.content.ClipData;
import android.content.ComponentName;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ActivityInfo;
import android.content.pm.ApplicationInfo;
import android.content.pm.ConfigurationInfo;
import android.content.pm.FeatureInfo;
import android.content.pm.IPackageManager;
import android.content.pm.InstrumentationInfo;
import android.content.pm.PackageInfo;
import android.content.pm.ParceledListSlice;
import android.content.pm.PathPermission;
import android.content.pm.PermissionInfo;
import android.content.pm.ProviderInfo;
import android.content.pm.ProviderInfoList;
import android.content.pm.ServiceInfo;
import android.content.pm.SharedLibraryInfo;
import android.content.res.CompatibilityInfo;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.Gainmap;
import android.graphics.Rect;
import android.hardware.OverlayProperties;
import android.hardware.display.WifiDisplayStatus;
import android.view.Display;
import android.view.DisplayInfo;
import android.view.InputChannel;
import android.view.InputDevice;
import android.view.KeyCharacterMap;
import android.view.InsetsSource;
import android.view.InsetsSourceControl;
import android.view.InsetsState;
import android.view.PointerIcon;
import android.os.UserHandle;
import android.text.InputType;
import android.text.TextUtils;
import android.view.autofill.AutofillId;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.ImeTracker;
import android.view.inputmethod.InputBinding;
import android.view.inputmethod.SurroundingText;
import android.webkit.WebViewFactory;
import android.webkit.WebViewProviderResponse;
import android.location.GnssCapabilities;
import android.location.LastLocationRequest;
import android.location.provider.ProviderProperties;
import android.window.IOnBackInvokedCallback;
import android.window.ImeOnBackInvokedDispatcher;
import android.window.OnBackInvokedCallbackInfo;
import android.window.OnBackInvokedDispatcher;
import com.android.internal.infra.AndroidFuture;
import com.android.internal.inputmethod.InputBindResult;
import com.android.internal.inputmethod.InputConnectionCommandHeader;
import com.android.internal.inputmethod.InputMethodInfoSafeList;
import com.android.internal.pm.pkg.component.ParsedIntentInfoImpl;
import android.view.SurfaceControl;
import android.view.WindowInsets;
import android.view.WindowManager;
import android.view.WindowRelayoutResult;
import android.window.ClientWindowFrames;
import android.util.MergedConfiguration;
import android.util.SparseArray;
import android.net.Uri;
import android.os.Binder;
import android.os.Bundle;
import android.os.IBinder;
import android.os.LocaleList;
import android.os.Parcel;
import android.os.ParcelFileDescriptor;
import android.os.Parcelable;
import android.os.PatternMatcher;
import android.os.UserHandle;
import android.os.storage.StorageVolume;
import android.window.ActivityWindowInfo;
import android.window.SizeConfigurationBuckets;
import android.media.AudioAttributes;
import android.media.AudioDeviceAttributes;
import android.media.AudioDeviceInfo;
import android.media.AudioManager;
import android.media.AudioPlaybackConfiguration;
import android.media.VolumeInfo;
import android.media.IPlayer;
import android.media.PlayerBase;
import android.media.VolumeShaperConfiguration;
import android.media.VolumeShaperOperation;
import java.io.File;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.UUID;

public class ParcelTruth {
    static native byte[] roundTrip(String className, byte[] marshalled, int mode);
    /// The KeyCharacterMap's Parcel form (atl-kcm-parcel on Virtual.kcm, args[2]): the InputDevice codec reads its bytes against this. 0 when set, else -1 (lastError).
    static native int setKeyCharacterMap(byte[] map);
    static native String lastError();
    static native String refused();
    static native int startReg();
    /// The codec of `className` decodes the value at `in`'s position (every byte consumed) and encodes it into `out`, both Java Parcels with their objects: 0 = done, -1 = failed (lastError).
    static native int roundTripParcel(String className, Parcel in, Parcel out);
    /// The codec's has_file_descriptors of the value at `in`'s position: 1 or 0, -1 = failed (lastError).
    static native int rustHasFileDescriptors(String className, Parcel in);
    /// The Bundle at `in`'s position with callerUid `uid` and callerPid `pid` put by the codec, encoded into `out` (both Java Parcels with their objects): 0 = done, -1 = failed (lastError).
    static native int putCaller(Parcel in, Parcel out, int uid, int pid);
    /// The Bundle at `in`'s position with its Intent under `key` read by the codec and put back, encoded into `out`: 0 = done, -1 = failed (lastError).
    static native int reputIntent(Parcel in, Parcel out, String key);
    /// The key list the services log for the Bundle at `in`'s position, from the codec (Bundle::key_types); null = failed (lastError).
    static native String bundleKeyTypes(Parcel in);
    /// The custom PointerIcon at `in`'s position read with the codec (every byte consumed): the text it read; null = failed (lastError).
    static native String parseCustomIcon(Parcel in);

    static final int MODE_PLAIN = 0;
    static final int MODE_CORRUPT = 1;
    /// java.io.FileDescriptor only: the codec writes a descriptor and reads it back.
    static final int MODE_FD_SELF = 3;
    /// Bundle only: the input is two marshalled Bundles, A then B; the result is A with putAll(B).
    static final int MODE_PUT_ALL = 4;
    /// Bundle only: the input is a count and that many Account writeToParcel forms; the result is the KEY_ACCOUNTS Bundle of them.
    static final int MODE_ACCOUNTS = 5;
    /// The driver's argument (args[3], parcel.rs BREAK_PLAYER_CARD): the PlayerIdCard case runs with MODE_CORRUPT, so it must fail.
    static final String BREAK_PLAYER_CARD = "--break-player-card";
    static int failures = 0;

    public static void main(String[] args) {
        // args: libatl_parcel_truth.so, libandroid_runtime.so; the framework's natives registered as app_process does
        System.load(args[0]);
        System.load(args[1]);
        int reg = startReg();
        if (reg != 0) {
            System.out.println("pt fail startReg returned " + reg);
            System.exit(1);
        }
        // args[2]: the virtual keyboard's map as AOSP's loader writes it; every InputDevice carries these bytes
        byte[] keymap = readFile(args[2]);
        if (setKeyCharacterMap(keymap) != 0) {
            System.out.println("pt fail keymap " + lastError());
            System.exit(1);
        }
        ApplicationInfo ai = applicationInfo();
        ActivityInfo activity = activityInfo(ai);
        Configuration config = configuration();
        ProviderInfo provider = providerInfo(ai);
        Intent intent = intent();

        check("ApplicationInfo", ai, ApplicationInfo.CREATOR);
        // getApplicationInfo(GET_META_DATA): <application><meta-data> as Property.toBundle puts it (atl-services package.rs meta_bundle)
        ApplicationInfo withMeta = new ApplicationInfo(ai);
        withMeta.metaData = new Bundle();
        withMeta.metaData.putString("io.example.componentOverride", "io.example.Component");
        withMeta.metaData.putInt("io.example.resource", 0x01030005);
        withMeta.metaData.putBoolean("io.example.flag", true);
        withMeta.metaData.putFloat("io.example.ratio", 1.5f);
        check("ApplicationInfo:meta-data", withMeta, ApplicationInfo.CREATOR);
        check("ActivityInfo", activity, ActivityInfo.CREATOR);
        // <layout> as ParsedActivityUtils.parseActivityWindowLayout makes it (Angry Birds 2's launcher activity carries one); affinity set, every number off its default
        ActivityInfo withLayout = new ActivityInfo(activity);
        withLayout.windowLayout = new ActivityInfo.WindowLayout(640, 0.5f, -1, 0.75f, 0x11, 320, 240, "com.example.layout");
        check("ActivityInfo:window-layout", withLayout, ActivityInfo.CREATOR);
        // the values an activity sends with setTaskDescription (Activity.onApplyThemeResource, every themed launch)
        check("ActivityManager.TaskDescription", taskDescription(), ActivityManager.TaskDescription.CREATOR);
        // getInfoForIntentSender's answer for a record (package, uid, immutable, INTENT_SENDER_BROADCAST) and for a foreign sender (null, INVALID_UID, mutable, INTENT_SENDER_UNKNOWN)
        check("ActivityManager.PendingIntentInfo", new ActivityManager.PendingIntentInfo("com.example.atltest", 10123, true, ActivityManager.INTENT_SENDER_BROADCAST), ActivityManager.PendingIntentInfo.CREATOR);
        check("ActivityManager.PendingIntentInfo:unknown", new ActivityManager.PendingIntentInfo(null, -1, false, ActivityManager.INTENT_SENDER_UNKNOWN), ActivityManager.PendingIntentInfo.CREATOR);
        // noteOperation's answer (atl-services appops.rs): MODE_IGNORED for OP_GPS with a tag and a package, then MODE_ALLOWED for OP_RUN_IN_BACKGROUND with neither (both flag bits off)
        check("SyncNotedAppOp", new SyncNotedAppOp(AppOpsManager.MODE_IGNORED, AppOpsManager.OP_GPS, "tag", "com.example.atltest"), SyncNotedAppOp.CREATOR);
        check("SyncNotedAppOp:bare", new SyncNotedAppOp(AppOpsManager.MODE_ALLOWED, AppOpsManager.OP_RUN_IN_BACKGROUND, null, null), SyncNotedAppOp.CREATOR);
        // reportRuntimeAppOpAccessMessageAndGetConfig's answer for a package not sampled: OP_NONE, distance 0, an hour past an epoch time
        check("MessageSamplingConfig", new com.android.internal.app.MessageSamplingConfig(AppOpsManager.OP_NONE, 0, 1794712434158L + 3600000L), com.android.internal.app.MessageSamplingConfig.CREATOR);
        // getRunningAppProcesses' element: every field off its default, a reason component, pkgDeps null (the services' answer) and set
        check("ActivityManager.RunningAppProcessInfo", runningAppProcess(), ActivityManager.RunningAppProcessInfo.CREATOR);
        ActivityManager.RunningAppProcessInfo bare = new ActivityManager.RunningAppProcessInfo("com.example.atltest", 2, new String[] {"com.example.atltest"});
        check("ActivityManager.RunningAppProcessInfo:bare", bare, ActivityManager.RunningAppProcessInfo.CREATOR);
        // getMemoryInfo's out parameter: every long distinct (a swapped pair shows), lowMemory set
        ActivityManager.MemoryInfo mem = new ActivityManager.MemoryInfo();
        mem.advertisedMem = 17179869184L;
        mem.availMem = 9876543210L;
        mem.totalMem = 16694829056L;
        mem.threshold = 226492416L;
        mem.lowMemory = true;
        mem.hiddenAppThreshold = 226492417L;
        mem.secondaryServerThreshold = 226492418L;
        mem.visibleAppThreshold = 94371840L;
        mem.foregroundAppThreshold = 75497472L;
        check("ActivityManager.MemoryInfo", mem, ActivityManager.MemoryInfo.CREATOR);
        // the crash report an app's process sends as it dies (RuntimeInit's uncaught-exception handler): nine strings and one int, nulls where unset
        check("ApplicationErrorReport.ParcelableCrashInfo", crashInfo(), ApplicationErrorReport.ParcelableCrashInfo.CREATOR);
        // IDisplayManager.getDisplayInfo's record (DisplayInfo.writeToParcel): every field set off its default, its Mode arrays in use
        check("DisplayInfo", displayInfo(), DisplayInfo.CREATOR);
        check("Configuration", config, Configuration.CREATOR);
        check("CompatibilityInfo", CompatibilityInfo.DEFAULT_COMPATIBILITY_INFO, CompatibilityInfo.CREATOR);
        check("Intent", intent, Intent.CREATOR);
        Intent withSelector = new Intent(Intent.ACTION_MAIN);
        withSelector.setSelector(new Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_APP_BROWSER));
        check("Intent+selector", withSelector, Intent.CREATOR);
        // extras (Intent.writeToParcel: writeBundle(mExtras)): a non-null Bundle after the first putExtra
        check("Intent:extras", new Intent(intent).putExtra("k", 1).putExtra("s", "v"), Intent.CREATOR);
        // Intents inside extras (Instrumentation.execStartActivity -> collectExtraIntentKeys): mCreatorTokenInfo with a null token and two NestedIntentKeys (EXTRA_PARCEL, EXTRA_PARCEL_ARRAY)
        Intent nested = new Intent(Intent.ACTION_SEND).putExtra("next", new Intent(Intent.ACTION_VIEW))
                .putExtra("arr", new Parcelable[] {new Intent(Intent.ACTION_MAIN)});
        nested.collectExtraIntentKeys();
        check("Intent:nested", nested, Intent.CREATOR);
        // IActivityManager.registerReceiverWithFeature's filter: the lists the codec models, priority, order, autoVerify
        IntentFilter filter = new IntentFilter("com.example.A");
        filter.addAction("com.example.B");
        filter.addCategory(Intent.CATEGORY_DEFAULT);
        filter.addDataScheme("content");
        try {
            filter.addDataType("text/plain");
        } catch (IntentFilter.MalformedMimeTypeException e) {
            throw new IllegalStateException(e);
        }
        filter.setPriority(5);
        filter.setOrder(3);
        filter.setAutoVerify(true);
        check("IntentFilter", filter, IntentFilter.CREATOR);
        check("ProviderInfo", provider, ProviderInfo.CREATOR);
        check("ProviderInfoList", ProviderInfoList.fromList(Arrays.asList(provider)), ProviderInfoList.CREATOR);
        ContentProviderHolder holder = new ContentProviderHolder(provider);
        holder.noReleaseNeeded = true;
        check("ContentProviderHolder", holder, ContentProviderHolder.CREATOR);
        check("PackageInfo", packageInfo(ai), PackageInfo.CREATOR);
        // IWebViewUpdateService.waitForAndGetProvider's reply: no valid provider (null package, LIBLOAD_FAILED_LISTING_WEBVIEW_PACKAGES), and a provider found
        check("WebViewProviderResponse:none", new WebViewProviderResponse(null, WebViewFactory.LIBLOAD_FAILED_LISTING_WEBVIEW_PACKAGES), WebViewProviderResponse.CREATOR);
        check("WebViewProviderResponse", new WebViewProviderResponse(packageInfo(ai), WebViewFactory.LIBLOAD_SUCCESS), WebViewProviderResponse.CREATOR);
        check("LastLocationRequest", new LastLocationRequest.Builder()
                .setHiddenFromAppOps(true)
                .setAdasGnssBypass(false)
                .setLocationSettingsIgnored(true)
                .build(), LastLocationRequest.CREATOR);
        check("GnssCapabilities", new GnssCapabilities.Builder().build(), GnssCapabilities.CREATOR);
        check("ProviderProperties",
                new ProviderProperties.Builder()
                        .setHasNetworkRequirement(true)
                        .setHasSatelliteRequirement(true)
                        .setHasCellRequirement(false)
                        .setHasMonetaryCost(true)
                        .setHasAltitudeSupport(true)
                        .setHasSpeedSupport(false)
                        .setHasBearingSupport(true)
                        .setPowerUsage(ProviderProperties.POWER_USAGE_MEDIUM)
                        .setAccuracy(ProviderProperties.ACCURACY_COARSE)
                        .build(),
                ProviderProperties.CREATOR);
        // getPackageInfo with GET_SIGNATURES | GET_SIGNING_CERTIFICATES (PackageInfoCommonUtils.generate:196-219): the signer array and the SigningInfo, whose public keys go as Serializable values
        check("PackageInfo:signatures", signedPackageInfo(ai, false), PackageInfo.CREATOR);
        // a signer with a rotation history (v3 lineage): signingInfo also carries the past certificates
        check("PackageInfo:signing-lineage", signedPackageInfo(ai, true), PackageInfo.CREATOR);
        check("ServiceInfo", serviceInfo(ai), ServiceInfo.CREATOR);
        check("PermissionInfo", permissionInfo(), PermissionInfo.CREATOR);
        // the installer's PackageInfo (PackageInfoCommonUtils.generate, every component flag): each component holds the package's own ApplicationInfo, so every later copy is a squashed back-reference
        check("PackageInfo:components", packageInfoComponents(ai), PackageInfo.CREATOR);
        // a manifest <data> filter: scheme, authorities (one wild, one with a port), a path and a scheme-specific part
        IntentFilter dataFilter = new IntentFilter(Intent.ACTION_VIEW);
        dataFilter.addCategory(Intent.CATEGORY_DEFAULT);
        dataFilter.addCategory(Intent.CATEGORY_BROWSABLE);
        dataFilter.addDataScheme("https");
        dataFilter.addDataAuthority("example.com", "443");
        dataFilter.addDataAuthority("*.example.org", null);
        dataFilter.addDataPath("/notes", PatternMatcher.PATTERN_PREFIX);
        dataFilter.addDataSchemeSpecificPart("//example.net/x", PatternMatcher.PATTERN_LITERAL);
        check("IntentFilter:data", dataFilter, IntentFilter.CREATOR);
        // one element of the installer's intents frames (ParsedComponentImpl's intents list)
        ParsedIntentInfoImpl intentInfo = new ParsedIntentInfoImpl();
        intentInfo.setHasDefault(true).setLabelRes(0x7f0f0001).setNonLocalizedLabel("Open").setIcon(0x7f080003);
        intentInfo.getIntentFilter().addAction(Intent.ACTION_SEND);
        intentInfo.getIntentFilter().addCategory(Intent.CATEGORY_DEFAULT);
        check("ParsedIntentInfo", intentInfo, ParsedIntentInfoImpl.CREATOR);
        check("ParsedIntentInfo:plain", new ParsedIntentInfoImpl(), ParsedIntentInfoImpl.CREATOR);
        check("ComponentName", new ComponentName("com.example.app", "com.example.app.Runner"), ComponentName.CREATOR);
        credentials();
        check("ConfigurationInfo", configurationInfo(), ConfigurationInfo.CREATOR);
        // IPackageInstallerSession.setChecksums' array element: a SHA-256 of 32 bytes (no padding) and a length that needs padding
        check("Checksum", new android.content.pm.Checksum(android.content.pm.Checksum.TYPE_WHOLE_SHA256, new byte[] {1, 2, 3, 4, 5}), android.content.pm.Checksum.CREATOR);
        networkStats();
        linkProperties();
        wifiInfo();
        // IPackageManager.getInstallSourceInfo: every name set (String8 update owner included), the initiating package's SigningInfo and a package source; then the services' answer, all null (a file install)
        check("InstallSourceInfo", new android.content.pm.InstallSourceInfo("com.example.init", signedPackageInfo(new ApplicationInfo(), false).signingInfo, "com.example.orig", "com.example.inst", "com.example.owner", 3),
                android.content.pm.InstallSourceInfo.CREATOR);
        check("InstallSourceInfo:none", new android.content.pm.InstallSourceInfo(null, null, null, null, null, 0), android.content.pm.InstallSourceInfo.CREATOR);
        // IPackageInstaller.createSession's params (every field off its default and distinct, so a swapped pair shows; no app icon: the codec reads one past and cannot re-encode it) and the
        // defaults; getSessionInfo's answer, alone and in getMySessions' list
        check("SessionParams", sessionParams(), android.content.pm.PackageInstaller.SessionParams.CREATOR);
        check("SessionParams:default", new android.content.pm.PackageInstaller.SessionParams(android.content.pm.PackageInstaller.SessionParams.MODE_FULL_INSTALL),
                android.content.pm.PackageInstaller.SessionParams.CREATOR);
        check("SessionInfo", sessionInfo(), android.content.pm.PackageInstaller.SessionInfo.CREATOR);
        check("ParceledListSlice:sessions", new ParceledListSlice<>(Arrays.asList(sessionInfo(), sessionInfo())), ParceledListSlice.CREATOR);
        // IContentService.getSyncAdapterTypes' element: the four flags alternate, so a swapped neighbour shows
        check("SyncAdapterType", new android.content.SyncAdapterType("org.atl.fixture.sync", "org.atl.fixture.account", true, false, true, false, "atl.SETTINGS", "com.example.app"), android.content.SyncAdapterType.CREATOR);
        // IContentService.sync / syncAsUser's SyncRequest (ContentResolver.requestSync): a one-off for an account and authority with custom extras and the config flags, and a periodic one (flex and run times)
        Bundle syncExtras = new Bundle();
        syncExtras.putString("atl.sync", "fixture");
        syncExtras.putBoolean(android.content.ContentResolver.SYNC_EXTRAS_MANUAL, true);
        check("SyncRequest", new android.content.SyncRequest.Builder().setSyncAdapter(new android.accounts.Account("atl", "org.atl.fixture.account"), "org.atl.fixture.sync")
                .setExtras(syncExtras).setExpedited(true).setNoRetry(true).syncOnce().build(), android.content.SyncRequest.CREATOR);
        check("SyncRequest:periodic", new android.content.SyncRequest.Builder().setSyncAdapter(new android.accounts.Account("atl", "org.atl.fixture.account"), "org.atl.fixture.sync")
                .syncPeriodic(3600, 600).setDisallowMetered(true).build(), android.content.SyncRequest.CREATOR);
        // IPackageManager.queryProperty's elements: each value type once (application ones have no class), then the reply list
        check("Property:string", new android.content.pm.PackageManager.Property("p.s", "v", "com.example.app", "com.example.app.Main"), android.content.pm.PackageManager.Property.CREATOR);
        check("Property:boolean", new android.content.pm.PackageManager.Property("p.b", true, "com.example.app", null), android.content.pm.PackageManager.Property.CREATOR);
        check("Property:float", new android.content.pm.PackageManager.Property("p.f", 1.5f, "com.example.app", null), android.content.pm.PackageManager.Property.CREATOR);
        check("Property:integer", new android.content.pm.PackageManager.Property("p.i", 7, false, "com.example.app", "com.example.app.Svc"), android.content.pm.PackageManager.Property.CREATOR);
        check("Property:resource", new android.content.pm.PackageManager.Property("p.r", 0x7f010000, true, "com.example.app", null), android.content.pm.PackageManager.Property.CREATOR);
        check("ParceledListSlice:properties", new ParceledListSlice<>(Arrays.asList(new android.content.pm.PackageManager.Property("p.s", "v", "com.example.app", null),
                new android.content.pm.PackageManager.Property("p.s", "w", "com.example.other", null))), ParceledListSlice.CREATOR);
        check("UserInfo", userInfo(), android.content.pm.UserInfo.CREATOR);
        check("InstrumentationInfo", instrumentationInfo(ai), InstrumentationInfo.CREATOR);
        // IPackageManager.queryInstrumentationAsUser's reply: the inline list, its element class written once
        check("ParceledListSlice", new ParceledListSlice<>(Arrays.asList(instrumentationInfo(ai), instrumentationInfo(ai))), ParceledListSlice.CREATOR);
        // IPackageManager.getSystemAvailableFeatures' reply: named features, then the GL ES entry (name null, PackageManagerService :5398)
        check("ParceledListSlice:features", new ParceledListSlice<>(Arrays.asList(featureInfo("android.hardware.touchscreen", 0), featureInfo("android.hardware.vulkan.level", 1), glEsFeature())), ParceledListSlice.CREATOR);
        // the shortcut service (atl-services shortcut.rs): what ShortcutManager sends (Builder: label, intent with extras -> persistable extras, rank, categories, resource icon, long-lived), the key-only
        // form (clone CLONE_REMOVE_NON_KEY_INFO), a conversation shortcut (persons, locus id, uri icon), and getShortcuts' list
        check("ShortcutInfo", shortcutInfo("a"), android.content.pm.ShortcutInfo.CREATOR);
        check("ShortcutInfo:key", shortcutInfo("a").clone(android.content.pm.ShortcutInfo.CLONE_REMOVE_NON_KEY_INFO), android.content.pm.ShortcutInfo.CREATOR);
        check("ShortcutInfo:person", conversationShortcut(), android.content.pm.ShortcutInfo.CREATOR);
        check("ParceledListSlice:shortcuts", new ParceledListSlice<>(Arrays.asList(shortcutInfo("a"), shortcutInfo("b"))), ParceledListSlice.CREATOR);
        check("NotificationChannel", notificationChannel("atl"), NotificationChannel.CREATOR);
        check("NotificationChannel:pattern", patternChannel(), NotificationChannel.CREATOR);
        // INotificationManager.createNotificationChannels' argument / getNotificationChannels' reply: the element class picks the codec
        check("ParceledListSlice:channels", new ParceledListSlice<>(Arrays.asList(notificationChannel("a"), patternChannel())), ParceledListSlice.CREATOR);
        check("NotificationChannelGroup", notificationChannelGroup("g"), NotificationChannelGroup.CREATOR);
        check("NotificationChannelGroup:bare", new NotificationChannelGroup("bare", "Bare"), NotificationChannelGroup.CREATOR);
        // INotificationManager.createNotificationChannelGroups' argument / getNotificationChannelGroups' reply: each element carries a nested slice of channels
        check("ParceledListSlice:groups", new ParceledListSlice<>(Arrays.asList(notificationChannelGroup("g"), new NotificationChannelGroup("bare", "Bare"))), ParceledListSlice.CREATOR);
        check("StorageStats", storageStats("com.example.app"), android.app.usage.StorageStats.CREATOR);
        check("StorageStats:user", storageStats(null), android.app.usage.StorageStats.CREATOR);
        check("UsageStats", usageStats("com.example.app"), android.app.usage.UsageStats.CREATOR);
        check("ParceledListSlice:usage", new ParceledListSlice<>(Arrays.asList(usageStats("com.example.app"), usageStats("com.example.other"))), ParceledListSlice.CREATOR);
        check("UsageEvents", new android.app.usage.UsageEvents(Arrays.asList(usageEvent(1, 1000L), usageEvent(23, 2000L)), new String[] {"com.example.app", "com.example.app.Main"}, true), android.app.usage.UsageEvents.CREATOR);
        check("UsageEvents:empty", new android.app.usage.UsageEvents(new java.util.ArrayList<>(), new String[0], true), android.app.usage.UsageEvents.CREATOR);
        check("UsageEventsQuery", new android.app.usage.UsageEventsQuery.Builder(5L, 9L).setEventTypes(1, 2).setPackageNames("com.example.app", "com.example.other").build(), android.app.usage.UsageEventsQuery.CREATOR);
        ClientTransaction transaction = new ClientTransaction();
        transaction.addTransactionItem(new LaunchActivityItem(null, intent, 3, activity, config, new Configuration(), 0,
                "com.example.referrer", null, 2, null, null, null, null, null, true, null, null, null, null, false, null, null,
                new ActivityWindowInfo()));
        check("ClientTransaction", transaction, ClientTransaction.CREATOR);
        // the lifecycle item a launch is followed by (ActivityTaskSupervisor.realStartActivityLocked: Launch, then Resume)
        checkTransactionResume("ClientTransaction:resume");
        // the items of a configuration change (ActivityRecord.scheduleConfigurationChanged, relaunchActivityLocked)
        IBinder itemToken = new Echo();
        checkTransactionItem("ClientTransaction:configuration-change",
                new ActivityConfigurationChangeItem(itemToken, config, new ActivityWindowInfo()), itemToken);
        checkTransactionItem("ClientTransaction:relaunch",
                new ActivityRelaunchItem(itemToken, null, null, ActivityInfo.CONFIG_SCREEN_SIZE, new MergedConfiguration(config, config), true, new ActivityWindowInfo()), itemToken);
        // the lifecycle items of an activity switch (ActivityRecord.startPausing, stopIfPossible, destroyIfPossible; a start of a stopped record: ActivityRecord.java:6055)
        checkTransactionItem("ClientTransaction:pause", new PauseActivityItem(itemToken, true, false, true, false), itemToken);
        checkTransactionItem("ClientTransaction:stop", new StopActivityItem(itemToken), itemToken);
        checkTransactionItem("ClientTransaction:destroy", new DestroyActivityItem(itemToken, true), itemToken);
        checkTransactionItem("ClientTransaction:start", new StartActivityItem(itemToken, null), itemToken);
        // ActivityResultItem (ActivityRecord.sendResult, a cancelled start): the token and the list, one ResultInfo with every field set (a binder caller), one with the nulls
        IBinder resultCaller = new Echo();
        checkTransactionItem("ClientTransaction:activity-result",
                new ActivityResultItem(itemToken, Arrays.asList(new ResultInfo("who", 7, -1, intent(), resultCaller), new ResultInfo(null, -1, 0, null, null))), itemToken);
        // ActivityThread.reportSizeConfigurations: an app with no size-qualified resource sends the flags alone; a full one every array and the long bit
        check("SizeConfigurationBuckets:none", new SizeConfigurationBuckets(new Configuration[0]), SizeConfigurationBuckets.CREATOR);
        Configuration sized = new Configuration();
        sized.screenWidthDp = 800;
        sized.screenHeightDp = 480;
        sized.smallestScreenWidthDp = 600;
        sized.screenLayout = Configuration.SCREENLAYOUT_SIZE_LARGE | Configuration.SCREENLAYOUT_LONG_YES;
        check("SizeConfigurationBuckets:all", new SizeConfigurationBuckets(new Configuration[] {sized}), SizeConfigurationBuckets.CREATOR);
        Configuration smallestOnly = new Configuration();
        smallestOnly.screenWidthDp = Configuration.SCREEN_WIDTH_DP_UNDEFINED;
        smallestOnly.smallestScreenWidthDp = 600;
        check("SizeConfigurationBuckets:smallest", new SizeConfigurationBuckets(new Configuration[] {smallestOnly}), SizeConfigurationBuckets.CREATOR);
        // IPackageManager.notifyDexLoad's classLoaderContextMap: dex path -> class loader context, a null value included
        HashMap<String, String> contexts = new HashMap<>();
        contexts.put("/data/app/com.example.app/base.apk", "PCL[]");
        contexts.put("/data/app/com.example.app/split.apk", null);
        checkMap("TypedMap", contexts);
        checkMap("TypedMap:null", null);
        // IApplicationThread.bindApplication's raw `in Map services` (AMS getCommonServicesLocked: name -> binder), a null value and a String value included
        HashMap<String, Object> services = new HashMap<>();
        services.put("window", new Echo());
        services.put("package", new Echo());
        services.put("absent", null);
        services.put("text", "value");
        checkRawMap("Map", services);
        checkRawMap("Map:null", null);
        // IPackageManager.requestPackageChecksums' trustedInstallers: two encoded certificates (odd length: the 4-byte padding) and a null element; null = TRUST_ALL; empty = TRUST_NONE
        checkList("List", Arrays.asList(new byte[] {0x30, (byte) 0x82, 0x01}, null, new byte[] {1, 2, 3, 4, 5}));
        checkList("List:null", null);
        checkList("List:empty", new java.util.ArrayList<>());
        // IApplicationThread.bindApplication's coreSettings: the empty Bundle M2 sends
        check("Bundle", new Bundle(), Bundle.CREATOR);
        // a non-empty Bundle: the codec copies its body verbatim
        Bundle entries = new Bundle();
        entries.putString("key", "value");
        entries.putInt("int", -7);
        entries.putBoolean("flag", true);
        check("Bundle:entries", entries, Bundle.CREATOR);
        // AMS merges instrumentation results (finishInstrumentationLocked: putAll) and makes the crash report's Bundle (putString): the codec's typed entries against Java's own
        Bundle more = new Bundle();
        more.putString("key", "replaced");
        more.putString("shortMsg", "Process crashed.");
        more.putString("none", null);
        more.putLong("long", -5000000000L);
        checkPutAll("Bundle:put-all", entries, more);
        // the account service's KEY_ACCOUNTS (getAccountsByFeatures, AccountManager.java:232): Parcelable[] of Account, length-prefixed (Parcel.isLengthPrefixed)
        checkAccounts("Bundle:accounts", new android.accounts.Account[] {
            new android.accounts.Account("tok", "org.atl.fixture.tokens"), new android.accounts.Account("second", "org.atl.fixture.tokens") });
        // objects in Bundles: androidx's InstrumentationConnection broadcasts extras that hold a binder (AOSP Bundles carry binders)
        Binder echo = new Echo();
        checkBinder("Bundle:binder", echo);
        checkDescriptors("Bundle:fd", echo);
        checkPutCaller("Bundle:put-caller", echo);
        checkPutCallerKinds("Bundle:put-caller-kinds", echo);
        checkIntentBinder("Intent:binder-extras", echo);
        checkKeyIntent("Bundle:key-intent", echo);
        checkKeyTypes("Bundle:key-types", echo);
        // the alarm path (atl-services alarm.rs): the operation a set alarm is matched by, its IIntentSender's binder
        checkPendingIntent("PendingIntent", echo);
        // IRollbackManager.commitRollback's statusReceiver (atl-services rollback.rs)
        checkIntentSender("IntentSender", echo);
        // INotificationManager.enqueueNotificationWithTag (atl-services notification.rs): a notification without binders byte-equal, and one with a contentIntent and an Action through Java Parcels
        check("Notification", notification(null), Notification.CREATOR);
        checkNotificationIntents("Notification:pending-intents", echo);
        checkNotificationReply("Notification:reply-bubble", echo);
        checkBubble("BubbleMetadata", echo);
        check("BubbleMetadata:shortcut", bubble(null, "atl-shortcut"), Notification.BubbleMetadata.CREATOR);
        check("RemoteInput", remoteInput(), android.app.RemoteInput.CREATOR);
        check("RemoteInput:bare", new android.app.RemoteInput.Builder("bare").build(), android.app.RemoteInput.CREATOR);

        // the window path (M3 slice 5): the LayoutParams IWindowSession receives, and the replies it sends (addToDisplayAsUser, relayout), each field off its default
        check("WindowManager.LayoutParams", layoutParams(), WindowManager.LayoutParams.CREATOR);
        check("InsetsState", insetsState(), InsetsState.CREATOR);
        check("ClientWindowFrames", clientWindowFrames(), ClientWindowFrames.CREATOR);
        check("MergedConfiguration", mergedConfiguration(config), MergedConfiguration.CREATOR);
        check("SurfaceControl", new SurfaceControl(), SurfaceControl.CREATOR);
        checkSurfaceControlPresent("SurfaceControl:native");
        check("InsetsSourceControl.Array", new InsetsSourceControl.Array(), InsetsSourceControl.Array.CREATOR);
        check("WindowRelayoutResult", windowRelayoutResult(config), WindowRelayoutResult.CREATOR);
        // the desktop's device list (atl-services input.rs): the virtual keyboard (-1) and the pointer, both with the staged map
        check("InputDevice", inputDevice(-1, "Virtual", "atl:virtual-keyboard", InputDevice.SOURCE_KEYBOARD, InputDevice.KEYBOARD_TYPE_ALPHABETIC, keymap), InputDevice.CREATOR);
        check("InputDevice:pointer", inputDevice(1, "ATL pointer", "atl:pointer", InputDevice.SOURCE_MOUSE, 0, keymap), InputDevice.CREATOR);
        check("Rect", new Rect(1, 2, 3, 4), Rect.CREATOR);
        // IWindowSession.setInsets' touchable region: an L shape (two rects) and the empty one
        android.graphics.Region region = new android.graphics.Region(0, 0, 10, 10);
        region.union(new Rect(0, 10, 4, 20));
        check("Region", region, android.graphics.Region.CREATOR);
        check("Region:empty", new android.graphics.Region(), android.graphics.Region.CREATOR);
        // IStatusBarService.requestAddTile's icon (atl-services status_bar.rs): a resource, a tinted one with a blend mode, a URI one
        check("Icon:resource", android.graphics.drawable.Icon.createWithResource("com.example.app", 0x7f080001), android.graphics.drawable.Icon.CREATOR);
        check("Icon:tinted", android.graphics.drawable.Icon.createWithResource("com.example.app", 0x7f080002).setTintList(android.content.res.ColorStateList.valueOf(0xff112233)).setTintBlendMode(android.graphics.BlendMode.SRC_OVER), android.graphics.drawable.Icon.CREATOR);
        check("Icon:uri", android.graphics.drawable.Icon.createWithContentUri("content://com.example.app/icon"), android.graphics.drawable.Icon.CREATOR);
        checkIconBitmapRefused("Icon:bitmap");
        // IDisplayManager.getStableDisplaySize's reply (atl-services display.rs): the default display's natural size
        check("Point", new android.graphics.Point(2880, 1800), android.graphics.Point.CREATOR);
        // IDisplayManager.getOverlaySupport's reply (atl-services display.rs overlay_support): AOSP's no-HWC default, built by its own native nCreateDefault
        check("OverlayProperties", OverlayProperties.getDefault(), OverlayProperties.CREATOR);
        // GrammaticalInflectionManager's AIDL argument (atl-services grammatical_inflection.rs): AttributionSource goes over the wire as its AttributionSourceState (the Java reading constructor needs a binder transaction), alone and with a chain
        android.content.AttributionSourceState source = new android.content.AttributionSourceState();
        source.pid = 4321;
        source.uid = 10123;
        source.packageName = "com.google.android.gms";
        source.next = new android.content.AttributionSourceState[0]; // AttributionSource always sets it: the generated field is null by default, which the non-nullable array refuses
        check("AttributionSource", source, android.content.AttributionSourceState.CREATOR);
        android.content.AttributionSourceState proxied = new android.content.AttributionSourceState();
        proxied.pid = 99;
        proxied.uid = 10456;
        proxied.deviceId = 2;
        proxied.packageName = "com.example.app";
        proxied.attributionTag = "tag";
        proxied.renouncedPermissions = new String[] {"android.permission.CAMERA", null};
        proxied.next = new android.content.AttributionSourceState[0];
        source.next = new android.content.AttributionSourceState[] {proxied};
        check("AttributionSource:chain", source, android.content.AttributionSourceState.CREATOR);
        // IDisplayManager.getWifiDisplayStatus's reply (atl-services display.rs): DisplayManagerService's status without a WifiDisplayAdapter
        check("WifiDisplayStatus", new WifiDisplayStatus(), WifiDisplayStatus.CREATOR);
        // the mount service's volume as StorageService builds it (StorageVolume.Builder: internal path = path; owner = user 0), without and with its storage UUID (UUID_DEFAULT parcels as a null string)
        check("StorageVolume", new StorageVolume.Builder("emulated;0", new File("/storage/emulated/0"), "Internal shared storage", UserHandle.SYSTEM, "mounted").setPrimary(true).setEmulated(true).build(), StorageVolume.CREATOR);
        check("StorageVolume:default-uuid", new StorageVolume.Builder("emulated;0", new File("/storage/emulated/0"), "Internal shared storage", UserHandle.SYSTEM, "mounted").setPrimary(true).setEmulated(true).setStorageUuid(android.os.storage.StorageManager.UUID_DEFAULT).build(), StorageVolume.CREATOR);
        // IStorageManager.getVolumes' elements: the internal and the emulated volume, no disk
        android.os.storage.VolumeInfo internal = new android.os.storage.VolumeInfo("private", android.os.storage.VolumeInfo.TYPE_PRIVATE, null, null);
        internal.state = android.os.storage.VolumeInfo.STATE_MOUNTED;
        internal.path = "/data";
        check("storage.VolumeInfo:private", internal, android.os.storage.VolumeInfo.CREATOR);
        android.os.storage.VolumeInfo shared = new android.os.storage.VolumeInfo("emulated;0", android.os.storage.VolumeInfo.TYPE_EMULATED, null, null);
        shared.mountFlags = android.os.storage.VolumeInfo.MOUNT_FLAG_PRIMARY | android.os.storage.VolumeInfo.MOUNT_FLAG_VISIBLE_FOR_WRITE;
        shared.mountUserId = 0;
        shared.state = android.os.storage.VolumeInfo.STATE_MOUNTED;
        shared.path = "/storage/emulated";
        shared.internalPath = "/storage/emulated";
        check("storage.VolumeInfo:emulated", shared, android.os.storage.VolumeInfo.CREATOR);
        // the locale service's replies (atl-services locale.rs): getSystemLocales (several tags, one tag) and getApplicationLocales with no per-app locales (the empty list)
        check("LocaleList", LocaleList.forLanguageTags("zh-TW,en-US"), LocaleList.CREATOR);
        check("LocaleList:one", LocaleList.forLanguageTags("en-US"), LocaleList.CREATOR);
        check("LocaleList:empty", LocaleList.getEmptyLocaleList(), LocaleList.CREATOR);
        // an app's WorkSource argument to IPowerManager.acquireWakeLock / IAlarmManager.set (atl-services power.rs): one uid with and without a package name, and chains (the count -1 / >= 0 forms)
        check("WorkSource", new android.os.WorkSource(10123, "com.google.android.gms"), android.os.WorkSource.CREATOR);
        check("WorkSource:uid", new android.os.WorkSource(10123), android.os.WorkSource.CREATOR);
        android.os.WorkSource chained = new android.os.WorkSource(10123, "com.google.android.gms");
        chained.createWorkChain().addNode(10123, "sync").addNode(10124, null);
        chained.createWorkChain().addNode(10125, "job");
        check("WorkSource:chains", chained, android.os.WorkSource.CREATOR);
        // an app's own Account argument to the account service (atl-services account.rs: addAccountExplicitly, getPassword, ...); accessId null
        check("Account", new android.accounts.Account("atl", "com.example.atltest"), android.accounts.Account.CREATOR);
        // an installer-read authenticator (atl-app-launcher package.rs; account.rs getAuthenticatorTypes): label/icon/prefs ids as the XML's resources give them, customTokens set
        check("AuthenticatorDescription", new android.accounts.AuthenticatorDescription("org.atl.fixture.account", "com.example.atltest", 0x7f0f0001, 0x7f020001, 0x7f020002, 0x7f050001, true), android.accounts.AuthenticatorDescription.CREATOR);
        checkInputChannel("InputChannel");
        check("PointerIcon", systemIcon(PointerIcon.TYPE_ARROW), PointerIcon.CREATOR);
        // TYPE_CUSTOM as AOSP writes it into a Parcel: in place (768 B), ashmem (16 KB > 12 KB), with a gainmap, and a nested gainmap (refused)
        checkPointerIconCustom("PointerIcon:custom", 16, 12, 3.5f, 4.25f, false, false);
        checkPointerIconCustom("PointerIcon:custom-ashmem", 64, 64, 40.5f, 21.25f, true, false);
        checkPointerIconCustom("PointerIcon:gainmap", 16, 12, 3.5f, 4.25f, true, true);
        checkPointerIconGainmapNested("PointerIcon:gainmap-nested");
        // the focus path: InputMethodManager.startInputInner sends both on every window focus gain (atl-services input_method.rs)
        check("EditorInfo", editorInfo(), EditorInfo.CREATOR);
        check("EditorInfo:empty", new EditorInfo(), EditorInfo.CREATOR);
        check("InputBindResult:no-ime", InputBindResult.NO_IME, InputBindResult.CREATOR);
        // the bind path (atl-services ime_bind.rs): the waiting result carries id + sequence; the session form differs only in the binder
        check("InputBindResult:waiting", new InputBindResult(InputBindResult.ResultCode.SUCCESS_WAITING_IME_SESSION, null, null, null, "atl/.InAppInputMethod", 1, false), InputBindResult.CREATOR);
        check("InputBinding", new InputBinding(null, null, 10123, 4567), InputBinding.CREATOR);
        // every IRemoteInputConnection call the in-app IME makes (atl-ime)
        check("InputConnectionCommandHeader", new InputConnectionCommandHeader(3), InputConnectionCommandHeader.CREATOR);
        checkCharSequence("CharSequence", "仮名😀");
        // getSurroundingText's answer (atl-ime field.rs): SurroundingText, and the done AndroidFuture carrying it (writeValue VAL_PARCELABLE, length-prefixed) or null
        check("SurroundingText", new SurroundingText("仮名😀", 1, 4, 7), SurroundingText.CREATOR);
        // AndroidFuture's constructor takes the main Looper's Handler (AndroidFuture.java:84, :114); the driver has no Looper otherwise
        if (android.os.Looper.getMainLooper() == null) android.os.Looper.prepareMainLooper();
        AndroidFuture<SurroundingText> surrounding = new AndroidFuture<>();
        surrounding.complete(new SurroundingText("typed from code仮名", 17, 17, 0));
        check("AndroidFuture:surrounding", surrounding, AndroidFuture.CREATOR);
        AndroidFuture<SurroundingText> none = new AndroidFuture<>();
        none.complete(null);
        check("AndroidFuture:null", none, AndroidFuture.CREATOR);
        checkImeDispatcher("ImeOnBackInvokedDispatcher");
        // IBatteryStats.takeUidSnapshotsAsync: the receiver's binder, and the snapshot a uid with no battery data gets (an empty writer)
        checkResultReceiver("ResultReceiver");
        checkHealthStatsParceler("HealthStatsParceler");
        // IWindowSession.setOnBackInvokedCallbackInfo's argument (atl-services window.rs)
        checkBackCallbackInfo("OnBackInvokedCallbackInfo");
        // show/hideSoftInput's token and getInputMethodList's empty answer (atl-services input_method.rs)
        checkImeToken("ImeTracker_Token");
        check("InputMethodInfoSafeList:empty", InputMethodInfoSafeList.empty(), InputMethodInfoSafeList.CREATOR);
        // the player path (AudioService.trackPlayer, atl-services audio.rs): the card SoundPool sends, its AudioAttributes (both tag forms), and the card's IPlayer binder
        boolean breakCard = args.length > 3 && BREAK_PLAYER_CARD.equals(args[3]);
        check("PlayerBase.PlayerIdCard", playerIdCard(null), PlayerBase.PlayerIdCard.CREATOR, breakCard ? MODE_CORRUPT : MODE_PLAIN);
        checkPlayerIdCardBinder("PlayerBase.PlayerIdCard:binder");
        checkFlattenedAttributes("AudioAttributes:flattened");
        // the absolute-volume seam (IAudioService.registerDeviceVolumeDispatcherForAbsoluteVolume, IAudioDeviceVolumeDispatcher): the device with and without a name, the stream volume set and unset
        check("AudioDeviceAttributes", new AudioDeviceAttributes(AudioDeviceAttributes.ROLE_OUTPUT, AudioDeviceInfo.TYPE_BUILTIN_SPEAKER, "atl:app", "atl app", new ArrayList<>(), new ArrayList<>()), AudioDeviceAttributes.CREATOR);
        check("AudioDeviceAttributes:short", new AudioDeviceAttributes(AudioDeviceAttributes.ROLE_OUTPUT, AudioDeviceInfo.TYPE_BUILTIN_SPEAKER, ""), AudioDeviceAttributes.CREATOR);
        mediaSessionCases();
        check("VolumeInfo", new VolumeInfo.Builder(AudioManager.STREAM_MUSIC).setMuted(true).setVolumeIndex(9).setMinVolumeIndex(0).setMaxVolumeIndex(15).build(), VolumeInfo.CREATOR);
        check("VolumeInfo:unset", new VolumeInfo.Builder(AudioManager.STREAM_MUSIC).build(), VolumeInfo.CREATOR);
        // IBatteryPropertiesRegistrar.getProperty's out value (atl-services battery.rs): both fields set, and the string left null as every numeric property leaves it
        check("BatteryProperty", batteryProperty(42L, "x"), android.os.BatteryProperty.CREATOR);
        check("BatteryProperty:null-string", batteryProperty(-7L, null), android.os.BatteryProperty.CREATOR);
        check("UserHandle", android.os.UserHandle.of(10), android.os.UserHandle.CREATOR);
        // atl-services safety_center.rs: the event an app sends, and what a disabled Safety Center answers (SafetyCenterDataFactory.getDefaultSafetyCenterData)
        android.safetycenter.SafetyEvent resolved = new android.safetycenter.SafetyEvent.Builder(android.safetycenter.SafetyEvent.SAFETY_EVENT_TYPE_RESOLVING_ACTION_FAILED).setSafetySourceIssueId("issue").setSafetySourceIssueActionId("action").build();
        check("SafetyEvent", resolved, android.safetycenter.SafetyEvent.CREATOR);
        check("SafetyEvent:refresh", new android.safetycenter.SafetyEvent.Builder(android.safetycenter.SafetyEvent.SAFETY_EVENT_TYPE_REFRESH_REQUESTED).setRefreshBroadcastId("broadcast").build(), android.safetycenter.SafetyEvent.CREATOR);
        check("SafetySourceErrorDetails", new android.safetycenter.SafetySourceErrorDetails(resolved), android.safetycenter.SafetySourceErrorDetails.CREATOR);
        android.safetycenter.SafetyCenterStatus unknown = new android.safetycenter.SafetyCenterStatus.Builder("", "").setSeverityLevel(android.safetycenter.SafetyCenterStatus.OVERALL_SEVERITY_LEVEL_UNKNOWN).build();
        check("SafetyCenterData:default", new android.safetycenter.SafetyCenterData.Builder(unknown).build(), android.safetycenter.SafetyCenterData.CREATOR);
        android.safetycenter.SafetyCenterStatus scanning = new android.safetycenter.SafetyCenterStatus.Builder("Scanning", "summary").setSeverityLevel(android.safetycenter.SafetyCenterStatus.OVERALL_SEVERITY_LEVEL_OK).setRefreshStatus(android.safetycenter.SafetyCenterStatus.REFRESH_STATUS_DATA_FETCH_IN_PROGRESS).build();
        check("SafetyCenterData:status", new android.safetycenter.SafetyCenterData.Builder(scanning).build(), android.safetycenter.SafetyCenterData.CREATOR);
        // atl-services time_detector.rs and time_zone_detector.rs: neighbouring fields differ, so a swapped pair shows
        android.os.UserHandle user = android.os.UserHandle.of(10);
        check("TimeCapabilitiesAndConfig", new android.app.time.TimeCapabilitiesAndConfig(
                new android.app.time.TimeCapabilities.Builder(user).setConfigureAutoDetectionEnabledCapability(android.app.time.Capabilities.CAPABILITY_NOT_SUPPORTED).setSetManualTimeCapability(android.app.time.Capabilities.CAPABILITY_NOT_ALLOWED).build(),
                new android.app.time.TimeConfiguration.Builder().setAutoDetectionEnabled(true).build()), android.app.time.TimeCapabilitiesAndConfig.CREATOR);
        check("TimeZoneCapabilitiesAndConfig", new android.app.time.TimeZoneCapabilitiesAndConfig(
                new android.app.time.TimeZoneDetectorStatus(android.app.time.DetectorStatusTypes.DETECTOR_STATUS_RUNNING,
                        new android.app.time.TelephonyTimeZoneAlgorithmStatus(android.app.time.DetectorStatusTypes.DETECTION_ALGORITHM_STATUS_NOT_SUPPORTED),
                        new android.app.time.LocationTimeZoneAlgorithmStatus(android.app.time.DetectorStatusTypes.DETECTION_ALGORITHM_STATUS_RUNNING,
                                android.app.time.LocationTimeZoneAlgorithmStatus.PROVIDER_STATUS_NOT_READY, null, android.app.time.LocationTimeZoneAlgorithmStatus.PROVIDER_STATUS_NOT_PRESENT, null)),
                new android.app.time.TimeZoneCapabilities.Builder(user).setConfigureAutoDetectionEnabledCapability(android.app.time.Capabilities.CAPABILITY_NOT_SUPPORTED).setUseLocationEnabled(true)
                        .setConfigureGeoDetectionEnabledCapability(android.app.time.Capabilities.CAPABILITY_NOT_APPLICABLE).setSetManualTimeZoneCapability(android.app.time.Capabilities.CAPABILITY_NOT_ALLOWED)
                        .setConfigureNotificationsEnabledCapability(android.app.time.Capabilities.CAPABILITY_POSSESSED).build(),
                new android.app.time.TimeZoneConfiguration.Builder().setAutoDetectionEnabled(true).setGeoDetectionEnabled(false).setNotificationsEnabled(true).build()), android.app.time.TimeZoneCapabilitiesAndConfig.CREATOR);

        selfTests(config, intent, entries);
        System.out.println("pt summary " + failures + " failed");
        System.exit(failures == 0 ? 0 : 1);
    }

    /// An EditorInfo with every field off its default: autofill id, extras, surrounding text, hint locales, MIME types, target user.
    static EditorInfo editorInfo() {
        EditorInfo e = new EditorInfo();
        e.inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_CAP_SENTENCES;
        e.imeOptions = EditorInfo.IME_ACTION_DONE;
        e.privateImeOptions = "com.example.opt";
        e.actionLabel = "Go";
        e.actionId = 7;
        e.initialSelStart = 1;
        e.initialSelEnd = 3;
        e.initialCapsMode = 0x2000;
        e.hintText = "hint";
        e.label = "label";
        e.packageName = "com.example.app";
        e.setAutofillId(new AutofillId(42));
        e.fieldId = 42;
        e.fieldName = "name";
        e.extras = new Bundle();
        e.extras.putString("key", "value");
        e.setInitialSurroundingText("hello world");
        e.hintLocales = LocaleList.forLanguageTags("en-US,fr");
        e.contentMimeTypes = new String[] {"image/png"};
        e.targetInputMethodUser = UserHandle.of(10);
        return e;
    }

    /// ImeOnBackInvokedDispatcher carries its ResultReceiver's binder: Java Parcel -> codec -> Java Parcel with its objects (roundTripParcel); every byte consumed, Java reads it back,
    /// and the binder Java re-writes from the read value is the original one.
    /// ImeTracker.Token carries a binder, so it goes through the parcel-copy path: the binder must come back the same object, the tag equal.
    static android.os.BatteryProperty batteryProperty(long v, String s) {
        android.os.BatteryProperty p = new android.os.BatteryProperty();
        p.setLong(v);
        p.setString(s);
        return p;
    }

    /// HealthStatsParceler throws on re-parcel once built from a Parcel, so no javaAgain: bytes equal Java's, then Java reads them whole and yields its HealthStats.
    static void checkHealthStatsParceler(String name) {
        Parcelable p = new android.os.health.HealthStatsParceler(new android.os.health.HealthStatsWriter(android.os.health.UidHealthStats.CONSTANTS));
        byte[] java = marshal(p);
        byte[] rust = roundTrip(p.getClass().getName(), java, MODE_PLAIN);
        if (rust == null) {
            result(false, name, "rust: " + lastError());
            return;
        }
        if (!Arrays.equals(java, rust)) {
            result(false, name, "rust bytes differ from java's at byte " + firstDiff(java, rust) + " (" + rust.length + " vs " + java.length + ")");
            return;
        }
        Parcel parcel = Parcel.obtain();
        parcel.unmarshall(rust, 0, rust.length);
        parcel.setDataPosition(0);
        android.os.health.HealthStatsParceler back = android.os.health.HealthStatsParceler.CREATOR.createFromParcel(parcel);
        int stopped = parcel.dataPosition();
        parcel.recycle();
        boolean ok = stopped == rust.length && back.getHealthStats() != null;
        result(ok, name, ok ? java.length + " bytes, java reads rust's bytes into a HealthStats" : "java read " + stopped + " of " + rust.length + " bytes");
    }

    static void checkImeToken(String name) {
        Binder binder = new Binder();
        ImeTracker.Token t = new ImeTracker.Token(binder, "atl:parcel-truth");
        Parcel in = written(t);
        in.setDataPosition(0);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.view.inputmethod.ImeTracker$Token", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        ImeTracker.Token back = ImeTracker.Token.CREATOR.createFromParcel(out);
        boolean ok = consumed && back.getBinder() == binder && t.getTag().equals(back.getTag());
        result(ok, name, ok ? "binder and tag survived java -> rust -> java" : "sizes " + in.dataSize() + "/" + out.dataSize() + ", binder " + back.getBinder() + ", tag " + back.getTag());
        in.recycle();
        out.recycle();
    }

    /// ResultReceiver is one strong binder: the codec must hand the same binder back.
    static void checkResultReceiver(String name) {
        Parcel in = Parcel.obtain();
        new android.os.ResultReceiver(null).writeToParcel(in, 0);
        in.setDataPosition(0);
        IBinder sent = in.readStrongBinder();
        in.setDataPosition(0);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.os.ResultReceiver", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        IBinder got = out.readStrongBinder();
        boolean ok = consumed && sent != null && got == sent;
        result(ok, name, ok ? "receiver's binder survived java -> rust -> java" : "sizes " + in.dataSize() + "/" + out.dataSize() + ", binder " + got + " vs " + sent);
        in.recycle();
        out.recycle();
    }

    static void checkImeDispatcher(String name) {
        ImeOnBackInvokedDispatcher d = new ImeOnBackInvokedDispatcher(null);
        Parcel in = written(d);
        in.readInt();
        IBinder sent = in.readStrongBinder();
        in.setDataPosition(0);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.window.ImeOnBackInvokedDispatcher", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        ImeOnBackInvokedDispatcher back = ImeOnBackInvokedDispatcher.CREATOR.createFromParcel(out);
        Parcel again = written(back);
        again.readInt();
        IBinder got = again.readStrongBinder();
        boolean ok = consumed && sent != null && got == sent;
        result(ok, name, ok ? "result receiver's binder survived java -> rust -> java" : "sizes " + in.dataSize() + "/" + out.dataSize() + ", binder " + got + " vs " + sent);
        in.recycle();
        out.recycle();
        again.recycle();
    }

    /// OnBackInvokedCallbackInfo as ViewRootImpl's dispatcher sends it (WindowOnBackInvokedDispatcher.setTopOnBackInvokedCallback): a callback binder and three ints with non-default values,
    /// through the parcel-copy path; the binder must come back the same object and every field equal.
    static void checkBackCallbackInfo(String name) {
        Binder binder = new Binder();
        // OnBackInvokedDispatcher.PRIORITY_OVERLAY, SystemOverrideOnBackInvokedCallback.OVERRIDE_MOVE_TASK_TO_BACK (1): values a default-zero codec would lose
        OnBackInvokedCallbackInfo info = new OnBackInvokedCallbackInfo(IOnBackInvokedCallback.Stub.asInterface(binder), OnBackInvokedDispatcher.PRIORITY_OVERLAY, true, 1);
        Parcel in = written(info);
        in.setDataPosition(0);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.window.OnBackInvokedCallbackInfo", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        OnBackInvokedCallbackInfo back = OnBackInvokedCallbackInfo.CREATOR.createFromParcel(out);
        boolean ok = consumed && back.getCallback().asBinder() == binder && back.getPriority() == OnBackInvokedDispatcher.PRIORITY_OVERLAY && back.isAnimationCallback() && back.getOverrideBehavior() == 1;
        result(ok, name, ok ? "callback binder and fields survived java -> rust -> java" : "sizes " + in.dataSize() + "/" + out.dataSize() + ", " + back);
        in.recycle();
        out.recycle();
    }

    /// A system icon as a receiver gets one: getSystemIcon(int) is private, and the public overload loads resources through a Context.
    static PointerIcon systemIcon(int type) {
        Parcel p = Parcel.obtain();
        p.writeInt(type);
        p.setDataPosition(0);
        PointerIcon icon = PointerIcon.CREATOR.createFromParcel(p);
        p.recycle();
        return icon;
    }

    /// PointerIcon.TYPE_CUSTOM as AOSP writes it into a Java Parcel: a w x h bitmap, hot spot, drop shadow, optional gainmap. parseCustomIcon must read it with every byte consumed and return the text Java wrote; the re-encode must be refused (the codec keeps no pixels to write back).
    static void checkPointerIconCustom(String name, int w, int h, float hotX, float hotY, boolean dropShadow, boolean gainmap) {
        String want = "custom " + w + "x" + h + " hot " + hotX + "," + hotY + " shadow " + (dropShadow ? 1 : 0) + (gainmap ? " gainmap" : "");
        Parcel in = writeIcon(pointerIcon(w, h, hotX, hotY, dropShadow, gainmap));
        // AOSP's writeBlob sends a blob above its 12 KB in-place limit (hwui Bitmap.cpp BLOB_INPLACE_LIMIT) as a descriptor; ARGB_8888 is 4 bytes a pixel
        boolean ashmem = w * h * 4 > 12 * 1024;
        if (in.hasFileDescriptors() != ashmem) {
            result(false, name, "parcel descriptors " + in.hasFileDescriptors() + ", AOSP writes " + (ashmem ? "ashmem" : "in place"));
            return;
        }
        String got = parseCustomIcon(in);
        if (got == null) {
            result(false, name, "rust: " + lastError());
            return;
        }
        if (!got.equals(want)) {
            result(false, name, "rust read \"" + got + "\", java wrote \"" + want + "\"");
            return;
        }
        in.setDataPosition(0);
        boolean refused = roundTripParcel(PointerIcon.class.getName(), in, Parcel.obtain()) == -1 && lastError().contains("encode refused");
        result(refused, name, refused ? want + (ashmem ? " (ashmem)" : " (in place)") + ", re-encode refused" : "re-encode not refused: " + lastError());
    }

    /// A bitmap Icon as AOSP writes it: the codec reads it with every byte consumed (the pixels are not kept), so the re-encode must be refused.
    static void checkIconBitmapRefused(String name) {
        Parcel in = Parcel.obtain();
        android.graphics.drawable.Icon.createWithBitmap(Bitmap.createBitmap(8, 8, Bitmap.Config.ARGB_8888)).writeToParcel(in, 0);
        in.setDataPosition(0);
        boolean refused = roundTripParcel(android.graphics.drawable.Icon.class.getName(), in, Parcel.obtain()) == -1 && lastError().contains("encode refused");
        result(refused, name, refused ? "decoded, re-encode refused" : "re-encode not refused: " + lastError());
    }

    /// A gainmap whose contents carry a gainmap of their own: AOSP writes it, the codec refuses the nesting (counted in refused()).
    static void checkPointerIconGainmapNested(String name) {
        Bitmap contents = Bitmap.createBitmap(4, 4, Bitmap.Config.ARGB_8888);
        contents.setGainmap(new Gainmap(Bitmap.createBitmap(2, 2, Bitmap.Config.ARGB_8888)));
        Bitmap bitmap = Bitmap.createBitmap(16, 12, Bitmap.Config.ARGB_8888);
        bitmap.setGainmap(new Gainmap(contents));
        String got = parseCustomIcon(writeIcon(PointerIcon.create(bitmap, 3.5f, 4.25f)));
        boolean ok = got == null && refused().contains("android.graphics.Gainmap.nested=");
        result(ok, name, ok ? "nested gainmap refused, counted" : "parsed " + got + "; " + lastError());
    }

    /// The icon as an app sets it with PointerIcon.create (gainmap contents 4x4).
    static PointerIcon pointerIcon(int w, int h, float hotX, float hotY, boolean dropShadow, boolean gainmap) {
        Bitmap bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
        if (gainmap) {
            bitmap.setGainmap(new Gainmap(Bitmap.createBitmap(4, 4, Bitmap.Config.ARGB_8888)));
        }
        PointerIcon icon = PointerIcon.create(bitmap, hotX, hotY);
        icon.setDrawNativeDropShadow(dropShadow);
        return icon;
    }

    /// The parcelable written into a fresh Parcel, rewound for the Rust reads.
    static Parcel writeIcon(Parcelable p) {
        Parcel in = Parcel.obtain();
        p.writeToParcel(in, 0);
        in.setDataPosition(0);
        return in;
    }

    /// A local binder that answers transaction 1: the string it reads, prefixed.
    static class Echo extends Binder {
        @Override
        protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) {
            reply.writeString("echo:" + data.readString());
            return true;
        }
    }

    static Bundle bundleWith(IBinder binder) {
        Bundle b = new Bundle();
        b.putString("key", "value");
        b.putBinder("binder", binder);
        return b;
    }

    /// The Parcel `p` wrote to, rewound for reading.
    static Parcel written(Parcelable p) {
        Parcel parcel = Parcel.obtain();
        p.writeToParcel(parcel, 0);
        parcel.setDataPosition(0);
        return parcel;
    }

    /// Calls `binder` as a client: transaction 1 with "ping" must answer "echo:ping".
    static boolean usable(IBinder binder) {
        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            data.writeString("ping");
            binder.transact(1, data, reply, 0);
            reply.setDataPosition(0);
            return "echo:ping".equals(reply.readString());
        } catch (android.os.RemoteException e) {
            return false;
        } finally {
            data.recycle();
            reply.recycle();
        }
    }

    /// A Bundle holding a string and a binder goes Java Parcel -> codec -> Java Parcel (the binder object is copied with the body): Java reads the very same Binder back, and it answers.
    static void checkBinder(String name, Binder echo) {
        Parcel in = written(bundleWith(echo));
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.os.Bundle", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        Bundle back = Bundle.CREATOR.createFromParcel(out);
        IBinder got = back.getBinder("binder");
        boolean ok = consumed && got == echo && "value".equals(back.getString("key")) && usable(got);
        result(ok, name, ok ? "binder survived java -> rust -> java: same object, answers a transaction" : "binder " + got + ", key " + back.getString("key") + ", sizes " + in.dataSize() + "/" + out.dataSize());
        in.recycle();
        out.recycle();
    }

    /// A PendingIntent is its IIntentSender's binder, and Parcel.marshall refuses a parcel holding one: Java Parcel -> codec -> Java Parcel, the same binder object back (PendingIntent.equals compares it), and it answers.
    static void checkPendingIntent(String name, Binder echo) {
        PendingIntent sent = new PendingIntent(IIntentSender.Stub.asInterface(echo));
        Parcel in = written(sent);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.app.PendingIntent", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        PendingIntent back = PendingIntent.CREATOR.createFromParcel(out);
        boolean ok = consumed && back != null && back.equals(sent) && usable(back.getTarget().asBinder());
        result(ok, name, ok ? "binder survived java -> rust -> java: equal to the sent PendingIntent, answers a transaction" : "consumed " + consumed + ", back " + back);
        in.recycle();
        out.recycle();
    }

    /// BubbleMetadata with an intent carries a binder, so Parcel.marshall refuses it: compare the intents after the round trip, as checkPendingIntent does.
    static void checkBubble(String name, Binder echo) {
        Notification.BubbleMetadata sent = bubble(new PendingIntent(IIntentSender.Stub.asInterface(echo)), null);
        Parcel in = written(sent);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.app.Notification$BubbleMetadata", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            in.recycle();
            out.recycle();
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        Notification.BubbleMetadata back = Notification.BubbleMetadata.CREATOR.createFromParcel(out);
        boolean ok = consumed && back != null && back.getIntent().equals(sent.getIntent()) && back.getDeleteIntent().equals(sent.getDeleteIntent())
                && usable(back.getIntent().getTarget().asBinder());
        result(ok, name, ok ? "binder survived java -> rust -> java: intent and delete intent equal, answers a transaction" : "consumed " + consumed + ", back " + back);
        in.recycle();
        out.recycle();
    }

    /// An IntentSender is its IIntentSender's binder, like a PendingIntent: the same binder object back.
    static void checkIntentSender(String name, Binder echo) {
        android.content.IntentSender sent = new android.content.IntentSender(IIntentSender.Stub.asInterface(echo));
        Parcel in = written(sent);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.content.IntentSender", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        android.content.IntentSender back = android.content.IntentSender.CREATOR.createFromParcel(out);
        boolean ok = consumed && back != null && back.equals(sent) && usable(back.getTarget().asBinder());
        result(ok, name, ok ? "binder survived java -> rust -> java: equal to the sent IntentSender, answers a transaction" : "consumed " + consumed + ", back " + back);
        in.recycle();
        out.recycle();
    }

    /// A notification as an app posts one, built field by field (Notification.Builder needs a Context): resource small icon, ticker, extras, category, colour, channel; `intent` non-null adds it as
    /// contentIntent and as an Action's intent, so writeToParcel also writes the allPendingIntents ArraySet.
    static Notification notification(PendingIntent intent) {
        Notification n = new Notification();
        n.icon = 0x7f020001;
        n.when = 1700000000000L;
        n.number = 3;
        n.tickerText = "ticker";
        n.category = Notification.CATEGORY_STATUS;
        n.color = 0xff336699;
        n.flags = Notification.FLAG_AUTO_CANCEL;
        n.extras.putString(Notification.EXTRA_TITLE, "Install");
        n.extras.putString(Notification.EXTRA_TEXT, "Get Google Play services");
        n.contentIntent = intent;
        n.actions = new Notification.Action[] {new Notification.Action(0x7f020002, "Open", intent)};
        try {
            Field f = Notification.class.getDeclaredField("mChannelId");
            f.setAccessible(true);
            f.set(n, "atl.test");
        } catch (ReflectiveOperationException e) {
            throw new RuntimeException(e);
        }
        return n;
    }

    /// Notification with PendingIntents: Java Parcel -> codec -> Java Parcel, every byte consumed and written back, the same binders (PendingIntent.equals), the channel kept.
    static void checkNotificationIntents(String name, Binder echo) {
        PendingIntent sent = new PendingIntent(IIntentSender.Stub.asInterface(echo));
        Parcel in = written(notification(sent));
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.app.Notification", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        Notification back = Notification.CREATOR.createFromParcel(out);
        boolean ok = consumed && sent.equals(back.contentIntent) && back.actions != null && back.actions.length == 1 && sent.equals(back.actions[0].actionIntent)
                && "atl.test".equals(back.getChannelId()) && usable(back.contentIntent.getTarget().asBinder());
        result(ok, name, ok ? "contentIntent and Action intent survived java -> rust -> java: equal PendingIntents, channel kept, binder answers" : "consumed " + consumed + ", back " + back);
        in.recycle();
        out.recycle();
    }

    /// BubbleMetadata as an app builds one: a resource icon, the PendingIntent, desired height, delete intent and flags; `shortcut` non-null builds the shortcut-id form instead (no intent, no icon).
    static Notification.BubbleMetadata bubble(PendingIntent intent, String shortcut) {
        if (shortcut != null) {
            return new Notification.BubbleMetadata.Builder(shortcut).setDesiredHeight(480).build();
        }
        return new Notification.BubbleMetadata.Builder(intent, android.graphics.drawable.Icon.createWithResource("android", android.R.drawable.ic_dialog_info))
                .setDesiredHeight(480)
                .setDeleteIntent(intent)
                .setAutoExpandBubble(true)
                .setSuppressNotification(true)
                .build();
    }

    /// RemoteInput as a chat app's reply action builds one: result key, label, choices, free-form text, a MIME type, the edit-before-sending flag and extras.
    static android.app.RemoteInput remoteInput() {
        Bundle extras = new Bundle();
        extras.putString("atl.hint", "reply");
        return new android.app.RemoteInput.Builder("reply")
                .setLabel("Reply")
                .setChoices(new CharSequence[] {"Yes", "No"})
                .setAllowFreeFormInput(true)
                .setAllowDataType("text/plain", true)
                .setEditChoicesBeforeSending(android.app.RemoteInput.EDIT_CHOICES_BEFORE_SENDING_ENABLED)
                .addExtras(extras)
                .build();
    }

    /// A reply notification: an Action with a RemoteInput and a BubbleMetadata (set on mBubbleMetadata, the field Builder fills). Java parcel -> codec -> Java parcel, every byte consumed,
    /// the reply's key and the bubble's intent back.
    static void checkNotificationReply(String name, Binder echo) {
        PendingIntent sent = new PendingIntent(IIntentSender.Stub.asInterface(echo));
        Notification n = notification(sent);
        n.actions = new Notification.Action[] {new Notification.Action.Builder(
                android.graphics.drawable.Icon.createWithResource("android", android.R.drawable.ic_dialog_info), "Reply", sent)
                .addRemoteInput(remoteInput())
                .build()};
        try {
            Field f = Notification.class.getDeclaredField("mBubbleMetadata");
            f.setAccessible(true);
            f.set(n, bubble(sent, null));
        } catch (ReflectiveOperationException e) {
            throw new RuntimeException(e);
        }
        Parcel in = written(n);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.app.Notification", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            in.recycle();
            out.recycle();
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        Notification back = Notification.CREATOR.createFromParcel(out);
        android.app.RemoteInput[] inputs = back.actions == null || back.actions.length != 1 ? null : back.actions[0].getRemoteInputs();
        boolean ok = consumed && inputs != null && inputs.length == 1 && "reply".equals(inputs[0].getResultKey())
                && back.getBubbleMetadata() != null && sent.equals(back.getBubbleMetadata().getIntent());
        result(ok, name, ok ? "reply Action and bubble survived java -> rust -> java: RemoteInput key, bubble intent equal" : "consumed " + consumed + ", back " + back);
        in.recycle();
        out.recycle();
    }

    /// AccountManagerService does options.putInt(KEY_CALLER_UID / KEY_CALLER_PID) on whatever Bundle the client passed (addAccountAndLogMetrics :3520-3523, getAuthToken :3120-3121), binders and descriptors
    /// included: the codec's put on an empty Bundle, one with a binder, one with a descriptor and one that already has callerUid, against Java's own Bundle.putInt on a copy. Parcels with objects have no bytes
    /// to compare, so: the keys in ArrayMap order (the reader appends them as written and fails on a repeated key), the values, the parcel's size, the same binder object answering, the descriptor still there.
    static void checkPutCaller(String name, Binder echo) {
        final int uid = 10003;
        final int pid = 4242;
        try {
            Bundle fd = new Bundle();
            fd.putString("key", "value");
            fd.putParcelable("pfd", ParcelFileDescriptor.open(new File("/dev/null"), ParcelFileDescriptor.MODE_READ_ONLY));
            Bundle stale = bundleWith(echo);
            stale.putInt("callerUid", 1);
            Bundle[] inputs = {new Bundle(), bundleWith(echo), fd, stale};
            StringBuilder said = new StringBuilder();
            boolean ok = true;
            for (Bundle b : inputs) {
                Bundle expected = new Bundle(b);
                expected.putInt("callerUid", uid);
                expected.putInt("callerPid", pid);
                Parcel in = written(b);
                Parcel want = written(expected);
                Parcel out = Parcel.obtain();
                if (putCaller(in, out, uid, pid) != 0) {
                    result(false, name, "rust: " + lastError());
                    return;
                }
                boolean sameSize = out.dataSize() == want.dataSize();
                out.setDataPosition(0);
                Bundle back = Bundle.CREATOR.createFromParcel(out);
                boolean descriptor = back.hasFileDescriptors() == b.hasFileDescriptors();
                boolean good = sameSize && descriptor;
                try {
                    good &= new ArrayList<>(back.keySet()).equals(new ArrayList<>(expected.keySet()));
                    good &= back.getInt("callerUid", -1) == uid && back.getInt("callerPid", -1) == pid;
                    good &= Objects.equals(back.getString("key"), b.getString("key"));
                    if (b.containsKey("binder")) {
                        IBinder got = back.getBinder("binder");
                        good &= got == echo && usable(got);
                    }
                } catch (RuntimeException e) {
                    good = false;
                    said.append(e).append(' ');
                }
                said.append(b.size()).append(good ? "+2ok " : "+2BAD(size " + sameSize + ", fd " + descriptor + ", keys " + back.keySet() + ") ");
                ok &= good;
                in.recycle();
                want.recycle();
                out.recycle();
            }
            result(ok, name, ok ? "callerUid/callerPid put like Bundle.putInt on empty, binder, descriptor and callerUid-already-there Bundles: " + said : said.toString());
        } catch (java.io.FileNotFoundException e) {
            result(false, name, "cannot open /dev/null: " + e);
        }
    }

    /// The same put over a client's options of every Parcel.writeValue kind a client may hand in (the entry walk must find each entry's end): the codec's output byte-equal to Java's Bundle.putInt on a copy
    /// when the body has no objects, and with a binder inside a nested Bundle next to the same kinds, equal in size and entry by entry. A kind the walk gets wrong refuses the put or shifts the entries after it.
    static void checkPutCallerKinds(String name, Binder echo) {
        final int uid = 10003;
        final int pid = 4242;
        android.accounts.Account account = new android.accounts.Account("n", "t");
        Bundle plain = new Bundle();
        plain.putString("a", "b");
        plain.putParcelable("acct", account);
        android.util.SparseArray<android.accounts.Account> sparse = new android.util.SparseArray<>();
        sparse.put(3, account);
        Bundle kinds = new Bundle();
        kinds.putString("str", "x");
        kinds.putString("nullstr", null);
        kinds.putInt("i", 1);
        kinds.putLong("l", 2L);
        kinds.putBoolean("z", true);
        kinds.putDouble("d", 1.5);
        kinds.putFloat("f", 2.5f);
        kinds.putShort("sh", (short) 3);
        kinds.putByte("by", (byte) 4);
        kinds.putChar("c", 'c');
        kinds.putCharSequence("cs", "seq");
        kinds.putCharSequenceArray("csa", new CharSequence[] {"one", "two"});
        kinds.putStringArray("sa", new String[] {"p", null, "q"});
        kinds.putIntArray("ia", new int[] {1, 2, 3});
        kinds.putLongArray("la", new long[] {1L});
        kinds.putBooleanArray("za", new boolean[] {true, false, true});
        kinds.putByteArray("ba", new byte[] {1, 2, 3});
        kinds.putDoubleArray("da", new double[] {0.5});
        kinds.putFloatArray("fa", new float[] {0.25f, 0.5f});
        kinds.putParcelable("acct", account);
        kinds.putParcelableArray("accts", new android.accounts.Account[] {account, account});
        kinds.putParcelableArrayList("acctl", new ArrayList<>(java.util.List.of(account)));
        kinds.putStringArrayList("list", new ArrayList<>(java.util.List.of("m", "n")));
        kinds.putSparseParcelableArray("sparse", sparse);
        kinds.putSerializable("ser", java.math.BigInteger.TEN);
        kinds.putBundle("nested", plain);
        kinds.putBundle("empty", new Bundle());
        Bundle withBinder = new Bundle(kinds);
        Bundle inner = new Bundle(plain);
        inner.putBinder("binder", echo);
        withBinder.putBundle("nestedBinder", inner);
        StringBuilder said = new StringBuilder();
        boolean ok = true;
        for (Bundle b : new Bundle[] {kinds, withBinder}) {
            Bundle expected = new Bundle(b);
            expected.putInt("callerUid", uid);
            expected.putInt("callerPid", pid);
            Parcel in = written(b);
            Parcel want = written(expected);
            Parcel out = Parcel.obtain();
            if (putCaller(in, out, uid, pid) != 0) {
                result(false, name, "rust: " + lastError());
                return;
            }
            boolean good = out.dataSize() == want.dataSize();
            if (b == kinds) {
                good &= java.util.Arrays.equals(out.marshall(), want.marshall());
            }
            out.setDataPosition(0);
            Bundle back = Bundle.CREATOR.createFromParcel(out);
            good &= new ArrayList<>(back.keySet()).equals(new ArrayList<>(expected.keySet()));
            good &= back.getInt("callerUid", -1) == uid && back.getInt("callerPid", -1) == pid && account.equals(back.getParcelable("acct", android.accounts.Account.class));
            Bundle nestedBack = back.getBundle("nested");
            good &= nestedBack != null && "b".equals(nestedBack.getString("a")) && java.math.BigInteger.TEN.equals(back.getSerializable("ser", java.math.BigInteger.class));
            if (b.containsKey("nestedBinder")) {
                Bundle held = back.getBundle("nestedBinder");
                good &= held != null && held.getBinder("binder") == echo && usable(held.getBinder("binder"));
            }
            said.append(b.size()).append(good ? "+2ok " : "+2BAD ");
            ok &= good;
            in.recycle();
            want.recycle();
            out.recycle();
        }
        result(ok, name, ok ? "callerUid/callerPid put over every common value kind, nested Bundles included: " + said : said.toString());
    }

    /// Session.checkKeyIntent reads KEY_INTENT as an Intent and puts it back (:5090-5132) in the Bundle an authenticator returns; the Intent's extras hold the authenticator's own binder (the response it was
    /// handed), and the Bundle holds more entries. The codec's read in place and put back, against Java: the Intent equal to the sent one, the extras' binder the same object and answering, the other entries intact.
    static void checkKeyIntent(String name, Binder echo) {
        Intent sent = new Intent("org.atl.fixture.SIGN_IN").setComponent(new ComponentName("org.atl.fixture", "org.atl.fixture.SignIn")).putExtras(bundleWith(echo));
        Bundle reply = new Bundle();
        reply.putString("authAccount", "someone");
        reply.putParcelable("intent", sent);
        reply.putBoolean("booleanResult", true);
        Parcel in = written(reply);
        Parcel out = Parcel.obtain();
        if (reputIntent(in, out, "intent") != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        Bundle back = Bundle.CREATOR.createFromParcel(out);
        Intent got = back.getParcelable("intent", Intent.class);
        IBinder binder = got == null ? null : got.getExtras().getBinder("binder");
        boolean ok = consumed && got != null && got.filterEquals(sent) && binder == echo && usable(binder)
            && "value".equals(got.getStringExtra("key")) && "someone".equals(back.getString("authAccount")) && back.getBoolean("booleanResult");
        result(ok, name, ok ? "KEY_INTENT with a binder in its extras read in place and put back: same Intent, same binder, other entries intact" : "consumed " + consumed + ", intent " + got + ", binder " + binder);
        in.recycle();
        out.recycle();
    }

    /// The diagnostic key list of the options an authenticator is called with (atl-services account_session.rs `log_options`): entry count, each key with its value's kind, nested Bundles' entries in braces,
    /// never a value. Against the list built from the Java Bundle's own entries and their classes (ArrayMap order = the order written), on a Play-like Bundle: a nested Bundle holding a binder, a String[] and a
    /// deeper Bundle, an empty Bundle, a Parcelable (its class named), and plain values; the binder entry makes the body object-carrying.
    static void checkKeyTypes(String name, Binder echo) {
        Bundle deep = new Bundle();
        deep.putLong("when", 5L);
        Bundle nested = new Bundle();
        nested.putBinder("binder", echo);
        nested.putStringArray("allowedDomains", new String[] {"a.example"});
        nested.putBundle("deep", deep);
        nested.putBoolean("flag", true);
        Bundle options = new Bundle();
        options.putString("androidPackageName", "com.android.vending");
        options.putInt("callerUid", 10003);
        options.putBundle("nested", nested);
        options.putBundle("empty", new Bundle());
        options.putParcelable("intent", new Intent("org.atl.fixture.SIGN_IN"));
        options.putIntArray("ints", new int[] {1, 2});
        Parcel in = written(options);
        String got = bundleKeyTypes(in);
        String want = keyTypesOf(options);
        result(want.equals(got), name, want.equals(got) ? want : "rust " + (got == null ? lastError() : got) + " java " + want);
        in.recycle();
    }

    /// The expected key list, from the Bundle API: `<n> keys: ` and `key=Kind` per entry, a Bundle's entries in braces.
    static String keyTypesOf(Bundle b) {
        return b.size() == 0 ? "0 keys" : b.size() + " keys: " + entriesOf(b);
    }

    static String entriesOf(Bundle b) {
        StringBuilder sb = new StringBuilder();
        for (String key : b.keySet()) {
            Object v = b.get(key);
            if (sb.length() > 0) {
                sb.append(' ');
            }
            sb.append(key).append('=');
            if (v instanceof String) {
                sb.append("String");
            } else if (v instanceof Integer) {
                sb.append("Int");
            } else if (v instanceof Long) {
                sb.append("Long");
            } else if (v instanceof Boolean) {
                sb.append("Boolean");
            } else if (v instanceof IBinder) {
                sb.append("IBinder");
            } else if (v instanceof String[]) {
                sb.append("String[]");
            } else if (v instanceof int[]) {
                sb.append("int[]");
            } else if (v instanceof Bundle) {
                sb.append("Bundle{").append(entriesOf((Bundle) v)).append('}');
            } else if (v instanceof Parcelable) {
                sb.append("Parcelable<").append(v.getClass().getName()).append('>');
            } else {
                sb.append("?").append(v == null ? "null" : v.getClass().getName());
            }
        }
        return sb.toString();
    }

    /// An Intent whose extras hold a binder, the same way.
    static void checkIntentBinder(String name, Binder echo) {
        Intent i = new Intent("com.example.BROADCAST").putExtras(bundleWith(echo));
        Parcel in = written(i);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.content.Intent", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        out.setDataPosition(0);
        Intent back = Intent.CREATOR.createFromParcel(out);
        IBinder got = back.getExtras().getBinder("binder");
        boolean ok = "com.example.BROADCAST".equals(back.getAction()) && got == echo && "value".equals(back.getStringExtra("key")) && usable(got);
        result(ok, name, ok ? "Intent extras' binder survived java -> rust -> java" : "action " + back.getAction() + ", binder " + got);
        in.recycle();
        out.recycle();
    }

    /// A ClientTransaction holding a ResumeActivityItem (the item ATL sends after a launch): its activity token is a binder (ActivityTransactionItem requires one), so the transaction goes
    /// Java Parcel -> codec -> Java Parcel with its objects (roundTripParcel). Java must read back one item equal to the original (same token object, same procState, isForward and
    /// compat flag, equals() compares them), a lifecycle item whose target state is ON_RESUME, and a token that still answers.
    static void checkTransactionResume(String name) {
        IBinder token = new Echo();
        ResumeActivityItem resume = new ResumeActivityItem(token, ActivityManager.PROCESS_STATE_UNKNOWN, true, false);
        ClientTransaction transaction = new ClientTransaction();
        transaction.addTransactionItem(resume);
        Parcel in = written(transaction);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.app.servertransaction.ClientTransaction", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        out.setDataPosition(0);
        List<ClientTransactionItem> items = ClientTransaction.CREATOR.createFromParcel(out).getTransactionItems();
        boolean ok = items.size() == 1 && resume.equals(items.get(0))
                && ((ActivityLifecycleItem) items.get(0)).getTargetState() == ActivityLifecycleItem.ON_RESUME
                && usable(token);
        boolean consumed = out.dataSize() == in.dataSize();
        result(ok && consumed, name, ok && consumed ? "resume item survived java -> rust -> java: equal fields, same token, ON_RESUME, answers a transaction"
                : "items " + items + ", sizes " + in.dataSize() + "/" + out.dataSize());
        in.recycle();
        out.recycle();
    }

    /// A ClientTransaction holding `item`, whose token is `token`: Java Parcel -> codec -> Java Parcel with its objects, as checkTransactionResume. Java must read back one equal item (its equals() compares every field), the same size, and a token that answers.
    static void checkTransactionItem(String name, ClientTransactionItem item, IBinder token) {
        ClientTransaction transaction = new ClientTransaction();
        transaction.addTransactionItem(item);
        Parcel in = written(transaction);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.app.servertransaction.ClientTransaction", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        out.setDataPosition(0);
        List<ClientTransactionItem> items = ClientTransaction.CREATOR.createFromParcel(out).getTransactionItems();
        boolean ok = items.size() == 1 && item.equals(items.get(0)) && usable(token) && out.dataSize() == in.dataSize();
        result(ok, name, ok ? "item survived java -> rust -> java: equal fields, same token, answers a transaction" : "items " + items + ", sizes " + in.dataSize() + "/" + out.dataSize());
        in.recycle();
        out.recycle();
    }

    /// hasFileDescriptors: the codec says what Java says (Bundle.hasFileDescriptors / Intent.hasFileDescriptors) for a Bundle with no objects, with a binder, and with a file descriptor; and the descriptor
    /// survives the codec (Java's Bundle read from the codec's output still has one).
    static void checkDescriptors(String name, Binder echo) {
        try {
            Bundle fd = new Bundle();
            fd.putParcelable("pfd", ParcelFileDescriptor.open(new File("/dev/null"), ParcelFileDescriptor.MODE_READ_ONLY));
            Bundle[] bundles = {new Bundle(), bundleWith(echo), fd};
            StringBuilder said = new StringBuilder();
            boolean ok = true;
            for (Bundle b : bundles) {
                Parcel in = written(b);
                int rust = rustHasFileDescriptors("android.os.Bundle", in);
                in.setDataPosition(0);
                Intent intent = new Intent("x").putExtras(b);
                Parcel inIntent = written(intent);
                int rustIntent = rustHasFileDescriptors("android.content.Intent", inIntent);
                int java = b.hasFileDescriptors() ? 1 : 0;
                said.append(java).append(rust).append(rustIntent).append(' ');
                ok &= rust == java && rustIntent == (intent.hasFileDescriptors() ? 1 : 0);
                in.recycle();
                inIntent.recycle();
            }
            Parcel in = written(fd);
            Parcel out = Parcel.obtain();
            boolean copied = roundTripParcel("android.os.Bundle", in, out) == 0;
            out.setDataPosition(0);
            boolean kept = copied && Bundle.CREATOR.createFromParcel(out).hasFileDescriptors();
            in.recycle();
            out.recycle();
            result(ok && kept, name, ok && kept ? "hasFileDescriptors (java rust-bundle rust-intent): " + said + "; the descriptor survives the codec" : "java/rust/rust-intent " + said + ", copied " + copied + ", kept " + kept + ", " + lastError());
        } catch (java.io.FileNotFoundException e) {
            result(false, name, "cannot open /dev/null: " + e);
        }
    }

    /// Sets a private or package field of a framework object (the values the public API does not set; a field the release lacks fails the run).
    static void setField(Object target, String field, Object value) {
        try {
            java.lang.reflect.Field f = target.getClass().getDeclaredField(field);
            f.setAccessible(true);
            f.set(target, value);
        } catch (ReflectiveOperationException e) {
            throw new IllegalStateException(field + ": " + e, e);
        }
    }

    /// Every LayoutParams field is off its default, the nullable ones included where a non-null value is modelled; providedInsets and paramsForRotation stay null.
    static WindowManager.LayoutParams layoutParams() {
        WindowManager.LayoutParams lp = new WindowManager.LayoutParams(WindowManager.LayoutParams.TYPE_BASE_APPLICATION, 0x01020304);
        lp.width = 1280;
        lp.height = 800;
        lp.x = -3;
        lp.y = 5;
        setField(lp, "privateFlags", 0x10);
        lp.softInputMode = 0x21;
        lp.layoutInDisplayCutoutMode = 1;
        lp.gravity = 0x33;
        lp.horizontalMargin = 0.25f;
        lp.verticalMargin = 0.5f;
        lp.format = 1;
        lp.windowAnimations = 0x7f010001;
        lp.alpha = 0.75f;
        lp.dimAmount = 0.5f;
        lp.screenBrightness = 0.125f;
        lp.buttonBrightness = 0.875f;
        lp.rotationAnimation = 2;
        lp.packageName = "com.example.atlwindow";
        setField(lp, "mTitle", "com.example.atlwindow/Main");
        lp.screenOrientation = 1;
        lp.preferredRefreshRate = 60f;
        lp.preferredDisplayModeId = 3;
        lp.preferredMinDisplayRefreshRate = 30f;
        lp.preferredMaxDisplayRefreshRate = 120f;
        lp.systemUiVisibility = 0x100;
        lp.subtreeSystemUiVisibility = 0x200;
        setField(lp, "hasSystemUiListeners", true);
        lp.inputFeatures = 0x4;
        lp.userActivityTimeout = 5000000000L;
        lp.surfaceInsets.set(1, 2, 3, 4);
        setField(lp, "hasManualSurfaceInsets", true);
        setField(lp, "receiveInsetsIgnoringZOrder", true);
        setField(lp, "preservePreviousSurfaceInsets", false);
        setField(lp, "accessibilityIdOfAnchor", 0x1122334455L);
        setField(lp, "accessibilityTitle", "a11y title");
        setField(lp, "mColorMode", 1);
        setField(lp, "hideTimeoutMilliseconds", 7000L);
        setField(lp.insetsFlags, "appearance", 0x5);
        setField(lp.insetsFlags, "behavior", 0x3);
        setField(lp, "mFitInsetsTypes", 0x7);
        setField(lp, "mFitInsetsSides", 0xf);
        setField(lp, "mFitInsetsIgnoringVisibility", true);
        setField(lp, "preferMinimalPostProcessing", true);
        setField(lp, "mBlurBehindRadius", 9);
        setField(lp, "mWallpaperTouchEventsEnabled", true);
        setField(lp, "forciblyShownTypes", 0x2);
        setField(lp, "mDisplayFlags", 0x3);
        setField(lp, "mDesiredHdrHeadroom", 2.5f);
        setField(lp, "mFrameRateBoostOnTouch", true);
        setField(lp, "mIsFrameRatePowerSavingsBalanced", true);
        return lp;
    }

    /// A bar and a navigation bar: one with a visible frame, flags, side hint and bounding rects; the other with the defaults.
    static InsetsSource insetsSource() {
        InsetsSource bar = new InsetsSource(0x11, WindowInsets.Type.statusBars());
        bar.setFrame(0, 0, 1280, 24);
        bar.setVisibleFrame(new Rect(0, 0, 1280, 20));
        bar.setVisible(true);
        bar.setFlags(0x2);
        setField(bar, "mSideHint", 0x5);
        bar.setBoundingRects(new Rect[] {new Rect(1, 2, 3, 4)});
        return bar;
    }

    static InsetsState insetsState() {
        InsetsState s = new InsetsState();
        s.setDisplayFrame(new Rect(0, 0, 1280, 800));
        s.setRoundedCornerFrame(new Rect(0, 0, 1280, 800));
        s.setSeq(7);
        s.addSource(insetsSource());
        InsetsSource nav = new InsetsSource(0x22, WindowInsets.Type.navigationBars());
        nav.setFrame(0, 776, 1280, 800);
        s.addSource(nav);
        return s;
    }

    static ClientWindowFrames clientWindowFrames() {
        ClientWindowFrames f = new ClientWindowFrames();
        f.frame.set(0, 0, 1280, 800);
        f.displayFrame.set(0, 0, 1280, 800);
        f.parentFrame.set(0, 24, 1280, 776);
        f.attachedFrame = new Rect(10, 20, 30, 40);
        f.isParentFrameClippedByDisplayCutout = true;
        f.compatScale = 0.75f;
        f.seq = 5;
        return f;
    }

    static MergedConfiguration mergedConfiguration(Configuration config) {
        Configuration override = new Configuration();
        override.densityDpi = 240;
        override.screenWidthDp = 411;
        return new MergedConfiguration(config, override);
    }

    static WindowRelayoutResult windowRelayoutResult(Configuration config) {
        WindowRelayoutResult r = new WindowRelayoutResult(clientWindowFrames(), mergedConfiguration(config), new SurfaceControl(), insetsState(), new InsetsSourceControl.Array());
        r.syncSeqId = 9;
        r.activityWindowInfo = new ActivityWindowInfo();
        return r;
    }

    /// A SurfaceControl with a native layer, as the window path's relayout reply carries it. The reference is written by hand in the layout SurfaceControl.java (writeToParcel)
    /// and libgui's SurfaceControl::writeToParcel define; Rust decodes it and re-encodes it, word for word, binder objects included. Not read with the CREATOR here: that makes
    /// libgui's SurfaceComposerClient, which waits for "SurfaceFlingerAIDL" (absent in this gate). The window gate has AOSP's Java and libgui read the bytes Rust writes.
    static void checkSurfaceControlPresent(String name) {
        IBinder client = new Binder();
        IBinder handle = new Binder();
        Parcel reference = Parcel.obtain();
        reference.writeString8("window-layer");
        reference.writeInt(1280);
        reference.writeInt(800);
        reference.writeInt(1);
        reference.writeStrongBinder(client);
        reference.writeStrongBinder(handle);
        reference.writeInt(7);
        reference.writeString("window-layer");
        reference.writeInt(0);
        reference.writeInt(1280);
        reference.writeInt(800);
        reference.writeInt(1);
        int[] want = words(reference);
        Parcel rust = Parcel.obtain();
        if (roundTripParcel("android.view.SurfaceControl", reference, rust) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        int[] back = words(rust);
        boolean ok = Arrays.equals(want, back);
        result(ok, name, ok ? want.length * 4 + " bytes: java's reference -> rust -> byte-equal, native layer and binders kept" : "rust re-encodes " + back.length + " words, the reference " + want.length + ", first difference at word " + firstWordDiff(want, back));
        reference.recycle();
        rust.recycle();
    }

    /// The parcel's data as ints from position 0; the position is left at 0.
    static int[] words(Parcel p) {
        p.setDataPosition(0);
        int[] w = new int[p.dataSize() / 4];
        for (int i = 0; i < w.length; i++) {
            w[i] = p.readInt();
        }
        p.setDataPosition(0);
        return w;
    }

    static int firstWordDiff(int[] a, int[] b) {
        int n = Math.min(a.length, b.length);
        for (int i = 0; i < n; i++) {
            if (a[i] != b[i]) {
                return i;
            }
        }
        return n;
    }

    /// An input channel pair's client end: Java -> codec -> Java with its descriptor and token (roundTripParcel); Java reads the copy back with the same name and a token.
    static void checkInputChannel(String name) {
        InputChannel[] pair = InputChannel.openInputChannelPair("atl-test");
        InputChannel client = pair[1];
        Parcel in = written(client);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.view.InputChannel", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            dumpParcel(name, in);
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        InputChannel back = InputChannel.CREATOR.createFromParcel(out);
        boolean ok = consumed && "atl-test".equals(back.getName()) && back.getToken() != null;
        result(ok, name, ok ? "input channel survived java -> rust -> java: same name, a token, descriptor copied" : "name " + back.getName() + ", consumed " + consumed + ", sizes " + in.dataSize() + "/" + out.dataSize());
        in.recycle();
        out.recycle();
    }

    static SharedLibraryInfo reparceled(SharedLibraryInfo s) {
        Parcel parcel = Parcel.obtain();
        s.writeToParcel(parcel, 0);
        parcel.setDataPosition(0);
        SharedLibraryInfo read = SharedLibraryInfo.CREATOR.createFromParcel(parcel);
        parcel.recycle();
        return read;
    }

    static ApplicationInfo applicationInfo() {
        ApplicationInfo ai = new ApplicationInfo();
        ai.packageName = "com.example.app";
        ai.name = "com.example.app.App";
        ai.className = "com.example.app.App";
        ai.processName = "com.example.app:main";
        ai.nonLocalizedLabel = "Example";
        ai.uid = 10123;
        ai.minSdkVersion = 21;
        ai.targetSdkVersion = 34;
        ai.compileSdkVersion = 35;
        ai.flags = ApplicationInfo.FLAG_HAS_CODE | ApplicationInfo.FLAG_ALLOW_BACKUP;
        ai.theme = 0x7f0e0001;
        ai.icon = 0x7f080002;
        ai.sourceDir = "/data/app/com.example.app/base.apk";
        ai.publicSourceDir = ai.sourceDir;
        ai.dataDir = "/data/user/0/com.example.app";
        ai.nativeLibraryDir = "/data/app/com.example.app/lib/x86_64";
        ai.splitNames = new String[] {"config.xxhdpi"};
        ai.splitDependencies = splitDependencies();
        ai.storageUuid = new UUID(0x0123456789abcdefL, 0x7edcba9876543210L);
        ai.setVersionCode(0x100000002L);
        ai.enabled = true;
        ai.category = ApplicationInfo.CATEGORY_PRODUCTIVITY;
        ai.appComponentFactory = "androidx.core.app.CoreComponentFactory";
        // the shape ComputerEngine gives an app of builtin libraries (SystemConfig `<library>`): a path, a name, dependencies that are themselves libraries; one with code paths instead
        SharedLibraryInfo base = new SharedLibraryInfo("/system/framework/android.test.base.jar", null, null, "android.test.base",
                SharedLibraryInfo.VERSION_UNDEFINED, SharedLibraryInfo.TYPE_BUILTIN, null, null, null, false);
        SharedLibraryInfo runner = new SharedLibraryInfo("/system/framework/android.test.runner.jar", null, null, "android.test.runner",
                SharedLibraryInfo.VERSION_UNDEFINED, SharedLibraryInfo.TYPE_BUILTIN, null, null, Arrays.asList(base), false);
        SharedLibraryInfo split = new SharedLibraryInfo(null, "com.example.lib", Arrays.asList("/data/app/a.apk", "/data/app/b.apk"), "com.example.lib",
                7L, SharedLibraryInfo.TYPE_DYNAMIC, null, null, null, false);
        ai.sharedLibraryFiles = new String[] {"/system/framework/android.test.runner.jar", "/system/framework/android.test.base.jar"};
        // as the activity manager hands them over, i.e. as read from a parcel: readParcelableList leaves an empty list where null was written, which Java then writes as a count 0
        ai.sharedLibraryInfos = Arrays.asList(reparceled(runner), reparceled(base), reparceled(split));
        return ai;
    }

    /** What SplitDependencyLoader.createDependenciesFromPackage builds for an isolated-splits package (the installer's frame of gms): the base has no parent (-1), split 1 loads on the base. */
    static SparseArray<int[]> splitDependencies() {
        SparseArray<int[]> deps = new SparseArray<>();
        deps.put(0, new int[] {-1});
        deps.put(1, new int[] {0});
        return deps;
    }

    static ActivityInfo activityInfo(ApplicationInfo ai) {
        ActivityInfo a = new ActivityInfo();
        a.name = "com.example.app.Main";
        a.packageName = ai.packageName;
        a.applicationInfo = ai;
        a.processName = ai.processName;
        a.exported = true;
        a.theme = 0x7f0e0002;
        a.launchMode = ActivityInfo.LAUNCH_SINGLE_TOP;
        a.flags = ActivityInfo.FLAG_HARDWARE_ACCELERATED;
        a.screenOrientation = ActivityInfo.SCREEN_ORIENTATION_PORTRAIT;
        a.configChanges = ActivityInfo.CONFIG_ORIENTATION | ActivityInfo.CONFIG_SCREEN_SIZE;
        a.softInputMode = 0x20;
        a.taskAffinity = "com.example.task";
        a.targetActivity = "com.example.app.Target";
        return a;
    }

    /// The default display's DisplayInfo as a test value (1280x800 at 60 Hz, 160 dpi: the model default of atl-services' display_model.rs): each field off its default, the nested
    /// parcelables null (the codec models them null only).
    static DisplayInfo displayInfo() {
        DisplayInfo info = new DisplayInfo();
        info.layerStack = 1;
        info.flags = 0x20;
        info.type = Display.TYPE_INTERNAL;
        info.displayId = Display.DEFAULT_DISPLAY;
        info.displayGroupId = 3;
        info.name = "ATL display";
        info.uniqueId = "local:0";
        info.appWidth = 1280;
        info.appHeight = 800;
        info.smallestNominalAppWidth = 800;
        info.smallestNominalAppHeight = 800;
        info.largestNominalAppWidth = 1280;
        info.largestNominalAppHeight = 1280;
        info.logicalWidth = 1280;
        info.logicalHeight = 800;
        info.rotation = 1;
        info.modeId = 1;
        info.renderFrameRate = 60f;
        info.hasArrSupport = true;
        info.supportedRefreshRates = new float[] {60f, 30f};
        info.defaultModeId = 1;
        info.userPreferredModeId = 2;
        info.supportedModes = new Display.Mode[] {
            new Display.Mode(1, 1280, 800, 60f, 60f, false, new float[] {30f, 48f}, new int[] {1, 3}),
            new Display.Mode(2, 1920, 1080, 50f, 49.9f, true, new float[0], new int[0]),
        };
        info.appsSupportedModes = new Display.Mode[] {
            new Display.Mode(1, 1280, 800, 60f),
        };
        info.colorMode = 1;
        info.supportedColorModes = new int[] {0, 7};
        info.isForceSdr = true;
        info.minimalPostProcessingSupported = true;
        info.logicalDensityDpi = 160;
        info.physicalXDpi = 159.5f;
        info.physicalYDpi = 160.5f;
        info.appVsyncOffsetNanos = 1000L;
        info.presentationDeadlineNanos = 2000000L;
        info.state = Display.STATE_ON;
        info.committedState = Display.STATE_ON;
        info.ownerUid = 10123;
        info.ownerPackageName = "com.example.owner";
        info.removeMode = 1;
        info.refreshRateOverride = 0f;
        info.brightnessMinimum = 0.1f;
        info.brightnessMaximum = 1.0f;
        info.brightnessDefault = 0.5f;
        info.brightnessDim = 0.2f;
        info.userDisabledHdrTypes = new int[] {2};
        info.installOrientation = 1;
        info.hdrSdrRatio = 1.5f;
        info.thermalBrightnessThrottlingDataId = "default";
        info.canHostTasks = true;
        return info;
    }

    /// ApplicationErrorReport.ParcelableCrashInfo as the uncaught-exception handler fills it: text in UTF-16 with one non-ASCII character, the handler's class set and the tag null.
    static ApplicationErrorReport.ParcelableCrashInfo crashInfo() {
        ApplicationErrorReport.ParcelableCrashInfo c = new ApplicationErrorReport.ParcelableCrashInfo();
        c.exceptionHandlerClassName = "com.android.internal.os.RuntimeInit$KillApplicationHandler";
        c.exceptionClassName = "java.lang.IllegalStateException";
        c.exceptionMessage = "IInputMethodManager is not available é";
        c.throwFileName = "InputMethodManager.java";
        c.throwClassName = "android.view.inputmethod.InputMethodManager";
        c.throwMethodName = "createRealInstance";
        c.throwLineNumber = 1640;
        c.stackTrace = "java.lang.IllegalStateException: IInputMethodManager is not available é\n\tat android.view.inputmethod.InputMethodManager.createRealInstance(InputMethodManager.java:1640)";
        c.crashTag = null;
        return c;
    }

    /// ActivityManager.TaskDescription with every field off its default (colours opaque, as the setters require; no icon, which the codec does not model).
    static ActivityManager.TaskDescription taskDescription() {
        ActivityManager.TaskDescription td = new ActivityManager.TaskDescription();
        td.setLabel("ATL window test");
        td.setPrimaryColor(0xff1565c0);
        td.setBackgroundColor(0xfffafafa);
        td.setBackgroundColorFloating(0xfff0f0f0);
        td.setStatusBarColor(0xff0d47a1);
        td.setNavigationBarColor(0xff000000);
        td.setSystemBarsAppearance(8);
        td.setTopOpaqueSystemBarsAppearance(4);
        td.setEnsureStatusBarContrastWhenTransparent(true);
        td.setEnsureNavigationBarContrastWhenTransparent(false);
        td.setResizeMode(2);
        td.setMinWidth(320);
        td.setMinHeight(480);
        td.setIconFilename("icon.png");
        return td;
    }

    /// ActivityManager.RunningAppProcessInfo with every field off its default.
    static ActivityManager.RunningAppProcessInfo runningAppProcess() {
        ActivityManager.RunningAppProcessInfo r = new ActivityManager.RunningAppProcessInfo("com.example.atltest:remote", 4321, new String[] {"com.example.atltest", "com.example.shared"});
        r.uid = 10123;
        r.pkgDeps = new String[] {"com.example.dep"};
        r.flags = ActivityManager.RunningAppProcessInfo.FLAG_HAS_ACTIVITIES;
        r.lastTrimLevel = 20;
        r.importance = ActivityManager.RunningAppProcessInfo.IMPORTANCE_CACHED;
        r.lru = 905;
        r.importanceReasonCode = ActivityManager.RunningAppProcessInfo.REASON_SERVICE_IN_USE;
        r.importanceReasonPid = 1234;
        r.importanceReasonComponent = new ComponentName("com.example.atltest", "com.example.atltest.Svc");
        r.importanceReasonImportance = 125;
        r.processState = 6;
        r.isFocused = true;
        r.lastActivityTime = 123456789012L;
        return r;
    }

    static Configuration configuration() {
        Configuration c = new Configuration();
        c.fontScale = 1.25f;
        c.mcc = 466;
        c.mnc = 92;
        c.setLocales(LocaleList.forLanguageTags("zh-TW,en-US"));
        c.densityDpi = 320;
        c.screenWidthDp = 411;
        c.screenHeightDp = 891;
        c.smallestScreenWidthDp = 411;
        c.orientation = Configuration.ORIENTATION_PORTRAIT;
        c.uiMode = Configuration.UI_MODE_TYPE_NORMAL | Configuration.UI_MODE_NIGHT_YES;
        c.windowConfiguration.setBounds(new Rect(0, 0, 1080, 2340));
        c.windowConfiguration.setAppBounds(new Rect(0, 80, 1080, 2340));
        c.seq = 7;
        return c;
    }

    static ProviderInfo providerInfo(ApplicationInfo ai) {
        ProviderInfo p = new ProviderInfo();
        p.name = "com.example.app.Provider";
        p.packageName = ai.packageName;
        p.applicationInfo = ai;
        p.authority = "com.example.provider";
        p.readPermission = "com.example.READ";
        p.exported = true;
        p.grantUriPermissions = true;
        p.initOrder = 5;
        return p;
    }

    static Intent intent() {
        Intent i = new Intent(Intent.ACTION_VIEW);
        i.setDataAndType(Uri.parse("content://com.example.provider/item/1"), "text/plain");
        i.setIdentifier("id-1");
        i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        i.setComponent(new ComponentName("com.example.app", "com.example.app.Main"));
        i.addCategory(Intent.CATEGORY_DEFAULT);
        i.setSourceBounds(new Rect(1, 2, 3, 4));
        return i;
    }

    /** A self-signed EC P-256 certificate (openssl req -x509, CN=ATL parcel test), DER in base64: SigningDetails derives its public key from it. */
    static final String TEST_CERT = "MIIBizCCATGgAwIBAgIUdj2Uu9nVgn3NHO2Gan5/6HfRrUUwCgYIKoZIzj0EAwIwGjEYMBYGA1UEAwwPQVRMIHBhcmNlbCB0ZXN0MCAXDTI2MTExMzEwMzY1NFoYDzIxMjYxMDIwMTAzNjU0WjAaMRgwFgYDVQQDDA9BVEwgcGFyY2VsIHRlc3QwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAAQ1BMU8rhSECrEBnZFASQOMWyAwHPtbiV6eo8PsKUChIWYklG5ByG6L/iP1WIAIjHDLfs0L5vgt0FwXgRJyKWm9o1MwUTAdBgNVHQ4EFgQUoSSaxGrkfLRBx9tHenh3868ZUYkwHwYDVR0jBBgwFoAUoSSaxGrkfLRBx9tHenh3868ZUYkwDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNIADBFAiB7QxKBFLCdj+Fqy4D48J9draPSRqS4BwKMoln3rGyePQIhAO7qWqKnu2BzIq8GI9gZiClIeEPWzFaIkidVqiHgwNMW";

    /** packageInfo with TEST_CERT as its one signer: v2, or v3 with itself as the rotation history. */
    static PackageInfo signedPackageInfo(ApplicationInfo ai, boolean lineage) {
        android.content.pm.Signature sig = new android.content.pm.Signature(android.util.Base64.decode(TEST_CERT, android.util.Base64.DEFAULT));
        android.content.pm.Signature[] sigs = {sig};
        android.content.pm.SigningDetails details;
        try {
            details = lineage
                    ? new android.content.pm.SigningDetails(sigs, android.content.pm.SigningDetails.SignatureSchemeVersion.SIGNING_BLOCK_V3, sigs)
                    : new android.content.pm.SigningDetails(sigs, android.content.pm.SigningDetails.SignatureSchemeVersion.SIGNING_BLOCK_V2);
        } catch (java.security.cert.CertificateException e) {
            throw new IllegalStateException(e);
        }
        PackageInfo p = packageInfo(ai);
        p.signatures = sigs;
        p.signingInfo = new android.content.pm.SigningInfo(details);
        return p;
    }

    static PackageInfo packageInfo(ApplicationInfo ai) {
        PackageInfo p = new PackageInfo();
        p.packageName = ai.packageName;
        p.versionName = "1.2.3";
        p.setLongVersionCode(0x100000002L);
        p.applicationInfo = ai;
        p.firstInstallTime = 1700000000000L;
        p.lastUpdateTime = 1700000001000L;
        p.gids = new int[] {3003};
        p.requestedPermissions = new String[] {"android.permission.INTERNET"};
        p.requestedPermissionsFlags = new int[] {PackageInfo.REQUESTED_PERMISSION_GRANTED};
        p.compileSdkVersion = 35;
        return p;
    }

    static ServiceInfo serviceInfo(ApplicationInfo ai) {
        ServiceInfo s = new ServiceInfo();
        s.name = "com.example.app.Sync";
        s.packageName = ai.packageName;
        s.applicationInfo = ai;
        s.processName = "com.example.app:sync";
        s.exported = true;
        s.permission = "android.permission.BIND_JOB_SERVICE";
        s.flags = ServiceInfo.FLAG_STOP_WITH_TASK;
        return s;
    }

    static PermissionInfo permissionInfo() {
        PermissionInfo p = new PermissionInfo();
        p.name = "com.example.app.permission.C2D";
        p.packageName = "com.example.app";
        p.protectionLevel = PermissionInfo.PROTECTION_SIGNATURE;
        p.group = "com.example.app.group";
        p.descriptionRes = 0x7f0f0002;
        p.nonLocalizedDescription = "Receive messages";
        return p;
    }

    /// generate's shape: two activities (one with a meta-data Bundle), a disabled receiver, a service, a provider, a permission, every component holding `ai` itself.
    static PackageInfo packageInfoComponents(ApplicationInfo ai) {
        PackageInfo p = packageInfo(ai);
        ActivityInfo main = activityInfo(ai);
        main.metaData = new Bundle();
        main.metaData.putString("unityplayer.UnityActivity", "true");
        main.metaData.putInt("io.example.resource", 0x7f030001);
        ActivityInfo alias = activityInfo(ai);
        alias.name = "com.example.app.Main.Green";
        alias.targetActivity = "com.example.app.Main";
        ActivityInfo receiver = activityInfo(ai);
        receiver.name = "com.example.app.Boot";
        receiver.enabled = false;
        p.activities = new ActivityInfo[] {main, alias};
        p.receivers = new ActivityInfo[] {receiver};
        p.services = new ServiceInfo[] {serviceInfo(ai)};
        // a provider with <grant-uri-permission> and <path-permission>; generate makes both arrays non-null
        ProviderInfo files = providerInfo(ai);
        files.uriPermissionPatterns = new PatternMatcher[] {new PatternMatcher("/shared/", PatternMatcher.PATTERN_PREFIX)};
        files.pathPermissions = new PathPermission[] {new PathPermission("/private", PatternMatcher.PATTERN_PREFIX, "com.example.READ", null)};
        p.providers = new ProviderInfo[] {files};
        p.permissions = new PermissionInfo[] {permissionInfo()};
        return p;
    }

    /// A NotificationChannel with every parcelled field off its default except the VibrationEffect (no codec; enableVibration leaves it null): sound + tagged attributes, a conversation, the hidden flags.
    static NotificationChannel notificationChannel(String id) {
        NotificationChannel c = new NotificationChannel(id, "Channel " + id, NotificationManager.IMPORTANCE_HIGH);
        c.setDescription("about " + id);
        c.setBypassDnd(true);
        c.setLockscreenVisibility(Notification.VISIBILITY_PRIVATE);
        c.setSound(Uri.parse("content://settings/system/notification_sound"), taggedAttributes());
        c.enableLights(true);
        c.setLightColor(0xff00ff00);
        c.enableVibration(true);
        c.setShowBadge(false);
        c.setGroup("group");
        c.setBlockable(true);
        c.setAllowBubbles(true);
        c.setConversationId("parent", "conversation");
        c.setDemoted(true);
        c.setImportantConversation(true);
        c.setDeleted(true);
        c.setDeletedTimeMs(1234567890123L);
        c.setImportanceLockedByCriticalDeviceFunction(true);
        c.setUserVisibleTaskShown(true);
        c.setOriginalImportance(NotificationManager.IMPORTANCE_LOW);
        c.lockFields(NotificationChannel.USER_LOCKED_SOUND);
        return c;
    }

    /// A StorageStats with every field off its default; a null package is a uid or user query.
    static android.app.usage.StorageStats storageStats(String pkg) {
        android.app.usage.StorageStats s = new android.app.usage.StorageStats();
        s.packageName = pkg;
        s.userHandle = 1;
        s.uid = 10042;
        s.codeBytes = 2;
        s.dataBytes = 3;
        s.cacheBytes = 4;
        s.dexoptBytes = 5;
        s.refProfBytes = 6;
        s.curProfBytes = 7;
        s.apkBytes = 8;
        s.libBytes = 9;
        s.dmBytes = 10;
        s.externalCacheBytes = 11;
        return s;
    }

    /// A UsageStats with every modelled field off its default.
    static android.app.usage.UsageStats usageStats(String pkg) {
        android.app.usage.UsageStats s = new android.app.usage.UsageStats();
        s.mPackageName = pkg;
        s.mBeginTimeStamp = 1;
        s.mEndTimeStamp = 2;
        s.mLastTimeUsed = 3;
        s.mLastTimeVisible = 4;
        s.mLastTimeComponentUsed = 5;
        s.mLastTimeForegroundServiceUsed = 6;
        s.mTotalTimeInForeground = 7;
        s.mTotalTimeVisible = 8;
        s.mTotalTimeForegroundServiceUsed = 9;
        s.mLaunchCount = 10;
        s.mAppLaunchCount = 11;
        s.mLastEvent = 12;
        s.mActivities.put(2, 1);
        s.mActivities.put(7, 2);
        return s;
    }

    /// An activity event with every field of a payload-free event set.
    static android.app.usage.UsageEvents.Event usageEvent(int type, long time) {
        android.app.usage.UsageEvents.Event e = new android.app.usage.UsageEvents.Event(type, time);
        e.mPackage = "com.example.app";
        e.mClass = "com.example.app.Main";
        e.mInstanceId = 3;
        e.mTaskRootPackage = "com.example.app";
        e.mTaskRootClass = "com.example.app.Root";
        e.mFlags = 1;
        return e;
    }

    /// A NotificationChannelGroup with every parcelled field off its default: description, blocked, a locked field and one channel.
    static NotificationChannelGroup notificationChannelGroup(String id) {
        NotificationChannelGroup g = new NotificationChannelGroup(id, "Group " + id);
        g.setDescription("about " + id);
        g.setBlocked(true);
        g.lockFields(NotificationChannelGroup.USER_LOCKED_BLOCKED_STATE);
        g.addChannel(notificationChannel(id + ".a"));
        return g;
    }

    /// A channel whose vibration pattern is set but whose VibrationEffect is null: setVibrationPattern would also build the effect (the effect API flag), so the field is set directly.
    static NotificationChannel patternChannel() {
        NotificationChannel c = new NotificationChannel("pattern", "Pattern", NotificationManager.IMPORTANCE_DEFAULT);
        // the default sound is a HierarchicalUri (Settings.System.DEFAULT_NOTIFICATION_URI), which NotificationChannel(Parcel) re-parses into a StringUri (:378): a channel read back writes type 1, so start from one
        c.setSound(Uri.parse(c.getSound().toString()), c.getAudioAttributes());
        try {
            Field f = NotificationChannel.class.getDeclaredField("mVibrationPattern");
            f.setAccessible(true);
            f.set(c, new long[] {0, 100, 50, 200});
        } catch (ReflectiveOperationException e) {
            throw new IllegalStateException(e);
        }
        return c;
    }

    /// The test package's InstrumentationInfo (AMS's instrumentation record), each field distinct from its default.
    static InstrumentationInfo instrumentationInfo(ApplicationInfo ai) {
        InstrumentationInfo i = new InstrumentationInfo();
        i.name = "com.example.app.test.Runner";
        i.packageName = "com.example.app.test";
        i.nonLocalizedLabel = "Example tests";
        i.icon = 0x7f080004;
        i.targetPackage = ai.packageName;
        i.targetProcesses = "*";
        i.sourceDir = ai.sourceDir;
        i.publicSourceDir = ai.publicSourceDir;
        i.splitNames = new String[] {"config.xxhdpi"};
        i.splitSourceDirs = new String[] {"/data/app/com.example.app/split_config.xxhdpi.apk"};
        i.splitPublicSourceDirs = i.splitSourceDirs;
        i.splitDependencies = ai.splitDependencies;
        i.dataDir = ai.dataDir;
        i.deviceProtectedDataDir = "/data/user_de/0/com.example.app";
        i.credentialProtectedDataDir = ai.dataDir;
        i.primaryCpuAbi = "x86_64";
        i.secondaryCpuAbi = "x86";
        i.nativeLibraryDir = ai.nativeLibraryDir;
        i.secondaryNativeLibraryDir = "/data/app/com.example.app/lib/x86";
        i.handleProfiling = true;
        i.functionalTest = true;
        return i;
    }

    static byte[] readFile(String path) {
        try {
            return java.nio.file.Files.readAllBytes(java.nio.file.Paths.get(path));
        } catch (java.io.IOException e) {
            throw new IllegalStateException(path + ": " + e);
        }
    }

    /// KeyCharacterMap's Java framing (android_view_KeyCharacterMap.cpp nativeWriteToParcel): deviceId, present, then libinput's form (the staged bytes).
    static byte[] framedMap(int deviceId, byte[] keymap) {
        return java.nio.ByteBuffer.allocate(8 + keymap.length).order(java.nio.ByteOrder.LITTLE_ENDIAN)
                .putInt(deviceId).putInt(1).put(keymap).array();
    }

    /// An InputDevice as the services build it (Builder values; the map read through KeyCharacterMap.CREATOR from the framed staged bytes, as Java's own reader does).
    static InputDevice inputDevice(int id, String name, String descriptor, int sources, int keyboardType, byte[] keymap) {
        Parcel in = Parcel.obtain();
        byte[] framed = framedMap(id, keymap);
        in.unmarshall(framed, 0, framed.length);
        in.setDataPosition(0);
        KeyCharacterMap kcm = KeyCharacterMap.CREATOR.createFromParcel(in);
        in.recycle();
        return new InputDevice.Builder()
                .setId(id)
                .setGeneration(1)
                .setName(name)
                .setDescriptor(descriptor)
                .setSources(sources)
                .setKeyboardType(keyboardType)
                .setKeyCharacterMap(kcm)
                .setEnabled(true)
                .build();
    }

    static byte[] marshal(Parcelable p) {
        Parcel parcel = Parcel.obtain();
        p.writeToParcel(parcel, 0);
        byte[] b = parcel.marshall();
        parcel.recycle();
        return b;
    }

    /// Java's reader on `bytes` (every byte consumed), then its writer again.
    static byte[] javaAgain(Parcelable.Creator<?> creator, byte[] bytes) {
        Parcel parcel = Parcel.obtain();
        parcel.unmarshall(bytes, 0, bytes.length);
        parcel.setDataPosition(0);
        Parcelable p = (Parcelable) creator.createFromParcel(parcel);
        int stopped = parcel.dataPosition();
        parcel.recycle();
        if (stopped != bytes.length) {
            throw new IllegalStateException("Java read " + stopped + " of " + bytes.length + " bytes");
        }
        return marshal(p);
    }

    static int firstDiff(byte[] a, byte[] b) {
        int n = Math.min(a.length, b.length);
        for (int i = 0; i < n; i++) {
            if (a[i] != b[i]) return i;
        }
        return n;
    }

    /// Failure dump: `bytes` as hex, 16 to a line (`hex <case> <offset>: <words>`), so a codec can be walked field by field against the bytes Java wrote.
    static void dumpHex(String name, byte[] bytes) {
        for (int off = 0; off < bytes.length; off += 16) {
            StringBuilder sb = new StringBuilder();
            for (int i = off; i < Math.min(off + 16, bytes.length); i++) {
                if (i % 4 == 0) sb.append(' ');
                sb.append(String.format("%02x", bytes[i] & 0xff));
            }
            System.out.println("hex " + name + " " + String.format("%04x", off) + ":" + sb);
        }
    }

    /// Failure dump of a Parcel that holds objects (binders, FDs), which marshall() refuses: its data is read back word by word from the start.
    static void dumpParcel(String name, Parcel p) {
        int n = p.dataSize() / 4 * 4;
        int at = p.dataPosition();
        p.setDataPosition(0);
        byte[] bytes = new byte[n];
        for (int i = 0; i < n; i += 4) {
            int w = p.readInt();
            bytes[i] = (byte) w;
            bytes[i + 1] = (byte) (w >> 8);
            bytes[i + 2] = (byte) (w >> 16);
            bytes[i + 3] = (byte) (w >> 24);
        }
        p.setDataPosition(at);
        dumpHex(name, bytes);
    }

    static void result(boolean ok, String name, String detail) {
        System.out.println("pt " + (ok ? "pass " : "fail ") + name + " " + detail);
        if (!ok) failures++;
    }

    /// IUserManager.getUserInfo's reply: every field set and distinct so a swapped pair shows (the strings, the longs, the booleans in order true / false / true).
    static android.content.pm.UserInfo userInfo() {
        android.content.pm.UserInfo u = new android.content.pm.UserInfo(0, "Owner", "/icon", 0xc13, "android.os.usertype.full.SYSTEM");
        u.serialNumber = 7;
        u.creationTime = 1_700_000_000_000L;
        u.lastLoggedInTime = 1_700_000_100_000L;
        u.lastLoggedInFingerprint = "fp";
        u.partial = true;
        u.preCreated = false;
        u.profileGroupId = 3;
        u.guestToRemove = true;
        u.restrictedProfileParentId = 5;
        u.profileBadge = 2;
        return u;
    }

    /// IActivityTaskManager.getDeviceConfigurationInfo's reply, each field distinct so a swapped pair shows: finger touch, qwerty, no navigation, hard keyboard, ES 3.1.
    static ConfigurationInfo configurationInfo() {
        ConfigurationInfo c = new ConfigurationInfo();
        c.reqTouchScreen = 3;
        c.reqKeyboardType = 2;
        c.reqNavigation = 1;
        c.reqInputFeatures = ConfigurationInfo.INPUT_FEATURE_HARD_KEYBOARD;
        c.reqGlEsVersion = 0x30001;
        return c;
    }

    /// One SystemConfig feature as PackageManagerService lists it; flags distinct from 0 so a dropped field shows.
    static FeatureInfo featureInfo(String name, int version) {
        FeatureInfo f = new FeatureInfo();
        f.name = name;
        f.version = version;
        f.flags = FeatureInfo.FLAG_REQUIRED;
        return f;
    }

    /// The package and user ShortcutInfo.Builder reads from its Context (ShortcutInfo(Builder): getPackageName, getUserId); nothing else of it is used.
    static android.content.Context shortcutContext() {
        return new android.content.ContextWrapper(null) {
            @Override
            public String getPackageName() {
                return "com.example.app";
            }

            @Override
            public int getUserId() {
                return 0;
            }
        };
    }

    /// A dynamic shortcut as an app builds it: label, long label, intent with an extra, rank, a category, a resource icon, long-lived.
    static android.content.pm.ShortcutInfo shortcutInfo(String id) {
        Intent intent = new Intent(Intent.ACTION_VIEW).setClassName("com.example.app", "com.example.app.Main").putExtra("chat", 42);
        return new android.content.pm.ShortcutInfo.Builder(shortcutContext(), id).setShortLabel("label " + id).setLongLabel("long " + id).setIntent(intent).setRank(2)
                .setCategories(new android.util.ArraySet<>(Arrays.asList("android.shortcut.conversation"))).setIcon(android.graphics.drawable.Icon.createWithResource("com.example.app", 0x7f010001))
                .setLongLived(true).build();
    }

    /// A conversation shortcut: two persons (one with a uri icon, one a bot), a locus id, an adaptive uri icon, an activity.
    static android.content.pm.ShortcutInfo conversationShortcut() {
        android.app.Person alice = new android.app.Person.Builder().setName("Alice").setKey("alice").setUri("tel:0").setImportant(true)
                .setIcon(android.graphics.drawable.Icon.createWithContentUri("content://com.example.app/alice")).build();
        android.app.Person bot = new android.app.Person.Builder().setName("Bot").setBot(true).build();
        return new android.content.pm.ShortcutInfo.Builder(shortcutContext(), "chat").setShortLabel("Alice").setIntents(new Intent[] {new Intent(Intent.ACTION_VIEW)})
                .setActivity(new ComponentName("com.example.app", "com.example.app.Main")).setPersons(new android.app.Person[] {alice, bot}).setLocusId(new android.content.LocusId("chat-1"))
                .setIcon(android.graphics.drawable.Icon.createWithAdaptiveBitmapContentUri("content://com.example.app/chat")).build();
    }

    /// getSystemAvailableFeatures' last entry: only reqGlEsVersion (ES 3.2).
    static FeatureInfo glEsFeature() {
        FeatureInfo f = new FeatureInfo();
        f.reqGlEsVersion = 0x30002;
        return f;
    }

    /// The credential service's requests: an option with allowed providers (an ArraySet of ComponentNames) and one with none.
    static void credentials() {
        android.os.Bundle data = new android.os.Bundle();
        data.putString("k", "v");
        java.util.Set<ComponentName> providers = java.util.Set.of(new ComponentName("com.example.app", "com.example.app.Provider"), new ComponentName("com.example.other", ".P"));
        android.credentials.CredentialOption restricted = new android.credentials.CredentialOption.Builder("type.a", data, new android.os.Bundle()).setAllowedProviders(providers).build();
        android.credentials.CredentialOption open = new android.credentials.CredentialOption.Builder("type.b", new android.os.Bundle(), data).setIsSystemProviderRequired(true).build();
        check("GetCredentialRequest", new android.credentials.GetCredentialRequest.Builder(data).addCredentialOption(restricted).addCredentialOption(open).setOrigin("https://example.com").build(),
                android.credentials.GetCredentialRequest.CREATOR);
        check("GetCredentialRequest:plain", new android.credentials.GetCredentialRequest.Builder(new android.os.Bundle()).addCredentialOption(open).build(), android.credentials.GetCredentialRequest.CREATOR);
        check("CreateCredentialRequest", new android.credentials.CreateCredentialRequest.Builder("type.a", data, new android.os.Bundle()).setOrigin("https://example.com").build(),
                android.credentials.CreateCredentialRequest.CREATOR);
        check("ClearCredentialStateRequest", new android.credentials.ClearCredentialStateRequest(data), android.credentials.ClearCredentialStateRequest.CREATOR);
        android.credentials.CredentialDescription description = new android.credentials.CredentialDescription("type.a", java.util.Set.of("element"), new java.util.ArrayList<>());
        check("RegisterCredentialDescriptionRequest", new android.credentials.RegisterCredentialDescriptionRequest(description), android.credentials.RegisterCredentialDescriptionRequest.CREATOR);
        check("UnregisterCredentialDescriptionRequest", new android.credentials.UnregisterCredentialDescriptionRequest(description), android.credentials.UnregisterCredentialDescriptionRequest.CREATOR);
        check("PrepareGetCredentialResponseInternal", new android.credentials.PrepareGetCredentialResponseInternal(true, null, false, false, null), android.credentials.PrepareGetCredentialResponseInternal.CREATOR);
    }

    static android.content.pm.PackageInstaller.SessionParams sessionParams() {
        android.content.pm.PackageInstaller.SessionParams p = new android.content.pm.PackageInstaller.SessionParams(
                android.content.pm.PackageInstaller.SessionParams.MODE_INHERIT_EXISTING);
        p.installFlags = 0x12;
        p.installLocation = 3;
        p.installReason = 4;
        p.installScenario = 5;
        p.sizeBytes = 6L << 40;
        p.appPackageName = "com.example.app";
        p.appLabel = "Label";
        p.originatingUri = android.net.Uri.parse("https://example.com/from");
        p.originatingUid = 10007;
        p.referrerUri = new android.net.Uri.Builder().scheme("https").authority("example.com").path("ref").build();
        p.abiOverride = "arm64-v8a";
        p.volumeUuid = "uuid";
        p.setPermissionState("android.permission.CAMERA", android.content.pm.PackageInstaller.SessionParams.PERMISSION_STATE_GRANTED);
        p.setPermissionState("android.permission.RECORD_AUDIO", android.content.pm.PackageInstaller.SessionParams.PERMISSION_STATE_DENIED);
        p.whitelistedRestrictedPermissions = Arrays.asList("android.permission.SEND_SMS", "android.permission.READ_SMS");
        p.autoRevokePermissionsMode = 1;
        p.installerPackageName = "com.example.installer";
        p.isMultiPackage = true;
        p.isStaged = false;
        p.forceQueryableOverride = true;
        p.requiredInstalledVersionCode = 7L << 33;
        p.setDataLoaderParams(android.content.pm.DataLoaderParams.forStreaming(new ComponentName("com.example.loader", "com.example.loader.Service"), "args"));
        p.rollbackDataPolicy = 1;
        p.rollbackLifetimeMillis = 8L << 35;
        p.rollbackImpactLevel = 2;
        p.requireUserAction = 9;
        p.packageSource = 10;
        p.applicationEnabledSettingPersistent = true;
        p.developmentInstallFlags = 11;
        p.unarchiveId = 12;
        p.dexoptCompilerFilter = "speed";
        p.isAutoInstallDependenciesEnabled = true;
        return p;
    }

    static android.content.pm.PackageInstaller.SessionInfo sessionInfo() {
        android.content.pm.PackageInstaller.SessionInfo i = new android.content.pm.PackageInstaller.SessionInfo();
        i.sessionId = 1234;
        i.userId = 10;
        i.installerPackageName = "com.example.installer";
        i.installerAttributionTag = "tag";
        i.resolvedBaseCodePath = "/data/app/x/base.apk";
        i.progress = 0.25f;
        i.sealed = true;
        i.active = false;
        i.mode = 2;
        i.installReason = 4;
        i.installScenario = 5;
        i.sizeBytes = 6L << 40;
        i.appPackageName = "com.example.app";
        i.appLabel = "Label";
        i.installLocation = 3;
        i.originatingUri = android.net.Uri.parse("https://example.com/from");
        i.originatingUid = 10007;
        i.referrerUri = android.net.Uri.parse("mailto:a@example.com");
        i.grantedRuntimePermissions = new String[] {"android.permission.CAMERA"};
        i.whitelistedRestrictedPermissions = Arrays.asList("android.permission.SEND_SMS");
        i.autoRevokePermissionsMode = 1;
        i.installFlags = 0x12;
        i.isMultiPackage = false;
        i.isStaged = true;
        i.forceQueryable = false;
        i.parentSessionId = -1;
        i.childSessionIds = new int[] {5, 6};
        i.isSessionApplied = true;
        i.isSessionReady = false;
        i.isSessionFailed = true;
        i.setSessionErrorCode(2, "failed");
        i.isCommitted = false;
        i.isPreapprovalRequested = true;
        i.rollbackDataPolicy = 1;
        i.rollbackLifetimeMillis = 8L << 35;
        i.rollbackImpactLevel = 2;
        i.createdMillis = 1_700_000_000_000L;
        i.requireUserAction = 9;
        i.installerUid = 10008;
        i.packageSource = 10;
        i.applicationEnabledSettingPersistent = false;
        i.pendingUserActionReason = 1;
        i.isAutoInstallingDependenciesEnabled = true;
        return i;
    }

    /// INetworkStatsSession's values: a table with a row in every column and the shape a query over no traffic has, a history with buckets and one that keeps only rx/tx bytes, a Wi-Fi template with each filter set.
    static void networkStats() {
        android.net.NetworkStats stats = new android.net.NetworkStats(4000L, 2);
        stats.insertEntry(new android.net.NetworkStats.Entry("wlan0", 10007, 1, 3, 1, 1, 1, 11L, 2L, 13L, 4L, 5L));
        check("NetworkStats", stats, android.net.NetworkStats.CREATOR);
        check("NetworkStats:empty", new android.net.NetworkStats(4000L, 24), android.net.NetworkStats.CREATOR);
        android.net.NetworkStatsHistory history = new android.net.NetworkStatsHistory(3_600_000L, 4, android.net.NetworkStatsHistory.FIELD_ALL);
        history.recordData(1_000L, 7_200_000L, new android.net.NetworkStats.Entry("wlan0", 10007, 1, 0, 1, 1, 1, 7_000L, 70L, 3_000L, 30L, 2L));
        check("NetworkStatsHistory", history, android.net.NetworkStatsHistory.CREATOR);
        check("NetworkStatsHistory:empty", new android.net.NetworkStatsHistory(7_200_000L, 0, android.net.NetworkStatsHistory.FIELD_RX_BYTES | android.net.NetworkStatsHistory.FIELD_TX_BYTES),
                android.net.NetworkStatsHistory.CREATOR);
        check("NetworkTemplate", new android.net.NetworkTemplate.Builder(android.net.NetworkTemplate.MATCH_WIFI)
                .setSubscriberIds(java.util.Set.of("310260000000000"))
                .setWifiNetworkKeys(java.util.Set.of("atl-key"))
                .setMeteredness(android.net.NetworkStats.METERED_YES)
                .build(), android.net.NetworkTemplate.CREATOR);
    }

    /// IConnectivityManager.getLinkProperties with the fields the connectivity service sets: with a proxy that has direct hosts, and without one. The proxy alone, and PROXY_CHANGE's "no proxy" object.
    static void linkProperties() {
        android.net.ProxyInfo proxy = android.net.ProxyInfo.buildDirectProxy("proxy.example", 3128, java.util.List.of("localhost", "*.lan"));
        check("ProxyInfo", proxy, android.net.ProxyInfo.CREATOR);
        check("ProxyInfo:none", android.net.ProxyInfo.buildDirectProxy("", 0, java.util.List.of()), android.net.ProxyInfo.CREATOR);
        android.net.LinkProperties link = new android.net.LinkProperties();
        link.setInterfaceName("eth7");
        link.addLinkAddress(new android.net.LinkAddress(android.net.InetAddresses.parseNumericAddress("192.0.2.10"), 24));
        link.addDnsServer(android.net.InetAddresses.parseNumericAddress("192.0.2.53"));
        link.addDnsServer(android.net.InetAddresses.parseNumericAddress("2001:db8::53"));
        link.setDomains("example.net lan");
        link.setMtu(1400);
        link.addRoute(new android.net.RouteInfo((android.net.IpPrefix) null, android.net.InetAddresses.parseNumericAddress("192.0.2.1"), "eth7"));
        check("LinkProperties", link, android.net.LinkProperties.CREATOR);
        link.setHttpProxy(proxy);
        check("LinkProperties:proxy", link, android.net.LinkProperties.CREATOR);
    }

    /// IWifiManager.getConnectionInfo's answer: a connection with an SSID, BSSID, network id and security type set (the SSID present path), and the same copied with every redaction
    /// (NetworkCapabilities REDACT_FOR_ACCESS_FINE_LOCATION 1 | REDACT_FOR_LOCAL_MAC_ADDRESS 2 | REDACT_FOR_NETWORK_SETTINGS 4), the shape the wifi service sends.
    static void wifiInfo() {
        android.net.wifi.WifiInfo info = new android.net.wifi.WifiInfo.Builder()
                .setSsid(new byte[] {'a', 't', 'l'})
                .setBssid("02:00:00:00:00:07")
                .setRssi(-60)
                .setNetworkId(3)
                .setCurrentSecurityType(2)
                .build();
        check("WifiInfo", info, android.net.wifi.WifiInfo.CREATOR);
        check("WifiInfo:redacted", info.makeCopy(1L | 2L | 4L), android.net.wifi.WifiInfo.CREATOR);
    }

    /** The media_session parcelables (media_session.rs): queue item and playback state keep their ranges as they came, so the cases carry spans, a custom action, an error text and extras. */
    static void mediaSessionCases() {
        android.os.Bundle extras = new android.os.Bundle();
        extras.putString("k", "v");
        android.text.SpannableString spanned = new android.text.SpannableString("title");
        spanned.setSpan(new android.text.style.StyleSpan(android.graphics.Typeface.BOLD), 0, 2, 0);
        android.os.Parcel token = android.os.Parcel.obtain();
        token.writeInt(10042);
        token.writeStrongBinder(new android.os.Binder());
        token.setDataPosition(0);
        checkToken("MediaSession.Token", android.media.session.MediaSession.Token.CREATOR.createFromParcel(token));
        token.recycle();
        android.media.MediaDescription description = new android.media.MediaDescription.Builder().setMediaId("m").setTitle(spanned).setSubtitle("s")
                .setIconUri(android.net.Uri.parse("content://a/icon")).setExtras(extras).setMediaUri(android.net.Uri.parse("https://a/b")).build();
        check("MediaSession.QueueItem", new android.media.session.MediaSession.QueueItem(description, 5), android.media.session.MediaSession.QueueItem.CREATOR);
        android.media.session.PlaybackState state = new android.media.session.PlaybackState.Builder()
                .setState(android.media.session.PlaybackState.STATE_PLAYING, 1234, 1.5f, 99).setBufferedPosition(2000).setActions(7).setActiveQueueItemId(5)
                .addCustomAction(new android.media.session.PlaybackState.CustomAction.Builder("a", spanned, 1).setExtras(extras).build())
                .setErrorMessage(spanned).setExtras(extras).build();
        check("PlaybackState", state, android.media.session.PlaybackState.CREATOR);
        check("MediaController.PlaybackInfo", new android.media.session.MediaController.PlaybackInfo(2, 2, 10, 4,
                new android.media.AudioAttributes.Builder().setUsage(android.media.AudioAttributes.USAGE_MEDIA).build(), "vol"), android.media.session.MediaController.PlaybackInfo.CREATOR);
        check("MediaRoute2Info", new android.media.MediaRoute2Info.Builder("r", "name").addFeature(android.media.MediaRoute2Info.FEATURE_LIVE_AUDIO)
                .setType(android.media.MediaRoute2Info.TYPE_BUILTIN_SPEAKER).setSystemRoute(true).setDescription("d").setClientPackageName("c")
                .setVolumeHandling(android.media.MediaRoute2Info.PLAYBACK_VOLUME_VARIABLE).setVolumeMax(15).setVolume(4).setExtras(extras)
                .setConnectionState(android.media.MediaRoute2Info.CONNECTION_STATE_CONNECTED).build(), android.media.MediaRoute2Info.CREATOR);
        check("RoutingSessionInfo", new android.media.RoutingSessionInfo.Builder("s", "c").addSelectedRoute("a").addTransferableRoute("b")
                .setSystemSession(true).setVolumeMax(15).setVolume(3).setControlHints(extras).build(), android.media.RoutingSessionInfo.CREATOR);
        check("RouteDiscoveryPreference", new android.media.RouteDiscoveryPreference.Builder(java.util.Collections.singletonList("f"), true)
                .setAllowedPackages(java.util.Collections.singletonList("p")).build(), android.media.RouteDiscoveryPreference.CREATOR);
        check("MediaMetadata", new android.media.MediaMetadata.Builder().putString(android.media.MediaMetadata.METADATA_KEY_TITLE, "t").putLong(android.media.MediaMetadata.METADATA_KEY_DURATION, 9).build(), android.media.MediaMetadata.CREATOR);
        check("Rating", android.media.Rating.newStarRating(android.media.Rating.RATING_5_STARS, 3f), android.media.Rating.CREATOR);
        check("KeyEvent", new android.view.KeyEvent(10, 20, android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, 1), android.view.KeyEvent.CREATOR);
    }

    /// A token holds its controller binder, so Parcel.marshall refuses it: both Parcels keep their objects.
    static void checkToken(String name, android.media.session.MediaSession.Token sent) {
        Parcel in = written(sent);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.media.session.MediaSession$Token", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        android.media.session.MediaSession.Token back = android.media.session.MediaSession.Token.CREATOR.createFromParcel(out);
        boolean ok = consumed && back.equals(sent);
        result(ok, name, ok ? "uid and controller binder survived java -> rust -> java" : "uid " + back.getUid() + ", sizes " + in.dataSize() + "/" + out.dataSize());
        in.recycle();
        out.recycle();
    }

    static void check(String name, Parcelable p, Parcelable.Creator<?> creator) {
        check(name, p, creator, MODE_PLAIN);
    }

    /// `mode` MODE_CORRUPT: the codec's bytes come back with one byte flipped (the PlayerIdCard break), so the comparison below must fail.
    static void check(String name, Parcelable p, Parcelable.Creator<?> creator, int mode) {
        String cls = p.getClass().getName();
        if (p.getClass().isAnonymousClass()) cls = p.getClass().getSuperclass().getName(); // CompatibilityInfo.DEFAULT_COMPATIBILITY_INFO is an anonymous subclass; a nested class keeps its `$` name
        byte[] java = marshal(p);
        byte[] rust = roundTrip(cls, java, mode);
        if (rust == null) {
            result(false, name, "rust: " + lastError());
            dumpHex(name, java);
            return;
        }
        if (!Arrays.equals(java, rust)) {
            result(false, name, "rust bytes differ from java's at byte " + firstDiff(java, rust) + " (" + rust.length + " vs " + java.length + ")");
            return;
        }
        byte[] again;
        try {
            again = javaAgain(creator, rust);
        } catch (RuntimeException e) {
            result(false, name, "java cannot read rust's bytes: " + e);
            return;
        }
        boolean ok = Arrays.equals(java, again);
        result(ok, name, ok ? java.length + " bytes, java -> rust -> java byte-equal" : "java re-encodes rust's bytes differently at byte " + firstDiff(java, again));
    }

    /// AudioAttributes with every field off its default: usage, content type, flags, two tags, a bundle (writeToParcel's array form and bundle marker).
    static AudioAttributes taggedAttributes() {
        Bundle extra = new Bundle();
        extra.putString("atl.key", "value");
        return new AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_GAME)
                .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                .setFlags(AudioAttributes.FLAG_LOW_LATENCY)
                .addTag("atl:first")
                .addTag("atl:second")
                .addBundle(extra)
                .build();
    }

    /// PlayerBase.PlayerIdCard as baseRegisterPlayer builds it (PlayerBase.java:126). The constructor is package-private, so reflection reaches it; the class and its CREATOR are public.
    static PlayerBase.PlayerIdCard playerIdCard(IPlayer player) {
        try {
            Constructor<PlayerBase.PlayerIdCard> c = PlayerBase.PlayerIdCard.class.getDeclaredConstructor(
                    int.class, AudioAttributes.class, IPlayer.class, int.class);
            c.setAccessible(true);
            return c.newInstance(AudioPlaybackConfiguration.PLAYER_TYPE_JAM_SOUNDPOOL, taggedAttributes(), player, 7);
        } catch (ReflectiveOperationException e) {
            throw new IllegalStateException(e);
        }
    }

    /// A local IPlayer (PlayerBase's IPlayerWrapper is private). Every call is a no-op: the case only needs the object's identity.
    static class PlayerStub extends IPlayer.Stub {
        public void start() {}
        public void pause() {}
        public void stop() {}
        public void setVolume(float vol) {}
        public void setPan(float pan) {}
        public void setStartDelayMs(int delayMs) {}
        public void applyVolumeShaper(VolumeShaperConfiguration configuration, VolumeShaperOperation operation) {}
    }

    /// The IPlayer binder goes Java Parcel -> codec -> Java Parcel with the body (as Bundle:binder does): Java reads the same IPlayer back, and the card equals the one sent.
    static void checkPlayerIdCardBinder(String name) {
        PlayerStub player = new PlayerStub();
        PlayerBase.PlayerIdCard sent = playerIdCard(player);
        Parcel in = written(sent);
        Parcel out = Parcel.obtain();
        if (roundTripParcel("android.media.PlayerBase$PlayerIdCard", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean consumed = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        PlayerBase.PlayerIdCard back = PlayerBase.PlayerIdCard.CREATOR.createFromParcel(out);
        boolean ok = consumed && back.mIPlayer == player && back.equals(sent);
        result(ok, name, ok ? "IPlayer survived java -> rust -> java: same object, card equal" : "IPlayer " + back.mIPlayer + ", sizes " + in.dataSize() + "/" + out.dataSize());
        in.recycle();
        out.recycle();
    }

    /// AudioAttributes written with FLATTEN_TAGS (the native marshalling's form): one flattened string, no bundle. Java's bytes must come back from the codec, and Java must write the same bytes from what it reads.
    static void checkFlattenedAttributes(String name) {
        AudioAttributes sent = new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA).addTag("atl:flat").build();
        Parcel p = Parcel.obtain();
        sent.writeToParcel(p, AudioAttributes.FLATTEN_TAGS);
        byte[] java = p.marshall();
        p.recycle();
        byte[] rust = roundTrip("android.media.AudioAttributes", java, MODE_PLAIN);
        if (rust == null) {
            result(false, name, "rust: " + lastError());
            dumpHex(name, java);
            return;
        }
        if (!Arrays.equals(java, rust)) {
            result(false, name, "rust bytes differ from java's at byte " + firstDiff(java, rust) + " (" + rust.length + " vs " + java.length + ")");
            return;
        }
        Parcel in = Parcel.obtain();
        in.unmarshall(rust, 0, rust.length);
        in.setDataPosition(0);
        AudioAttributes back = AudioAttributes.CREATOR.createFromParcel(in);
        boolean consumed = in.dataPosition() == rust.length;
        in.recycle();
        Parcel again = Parcel.obtain();
        back.writeToParcel(again, AudioAttributes.FLATTEN_TAGS);
        byte[] bytes = again.marshall();
        again.recycle();
        boolean ok = consumed && Arrays.equals(java, bytes) && back.equals(sent);
        result(ok, name, ok ? java.length + " bytes, flattened tags: java -> rust -> java byte-equal" : "consumed " + consumed + ", java re-encodes rust's bytes differently at byte " + firstDiff(java, bytes));
    }

    /// The account service's KEY_ACCOUNTS Bundle (getAccountsByFeatures): Rust decodes the accounts (count, then each writeToParcel) and writes the Bundle with a Parcelable[] value;
    /// the bytes must equal Java's putParcelableArray Bundle's, and Java must read the accounts back.
    static void checkAccounts(String name, android.accounts.Account[] accounts) {
        Parcel in = Parcel.obtain();
        in.writeInt(accounts.length);
        for (android.accounts.Account a : accounts) {
            a.writeToParcel(in, 0);
        }
        byte[] input = in.marshall();
        in.recycle();
        Bundle bundle = new Bundle();
        bundle.putParcelableArray("accounts", accounts);
        byte[] rust = roundTrip("android.os.Bundle", input, MODE_ACCOUNTS);
        if (rust == null) {
            result(false, name, "rust: " + lastError());
            return;
        }
        byte[] java = marshal(bundle);
        if (!Arrays.equals(java, rust)) {
            result(false, name, "rust bytes differ from java's at byte " + firstDiff(java, rust) + " (" + rust.length + " vs " + java.length + ")");
            return;
        }
        Parcel back = Parcel.obtain();
        back.unmarshall(rust, 0, rust.length);
        back.setDataPosition(0);
        Bundle read = back.readBundle(android.accounts.Account.class.getClassLoader());
        back.recycle();
        android.accounts.Account[] got = read.getParcelableArray("accounts", android.accounts.Account.class);
        boolean ok = Arrays.equals(accounts, got);
        result(ok, name, ok ? java.length + " bytes, byte-equal, " + got.length + " accounts read back" : "java reads " + Arrays.toString(got));
    }

    /// Bundle.putAll: the codec merges A and B (both marshalled into one input); the bytes must equal Java's merged Bundle's, and Java must read them back as the merged map.
    static void checkPutAll(String name, Bundle a, Bundle b) {
        Bundle merged = new Bundle(a);
        merged.putAll(b);
        byte[] ab = marshal(a);
        byte[] bb = marshal(b);
        byte[] input = Arrays.copyOf(ab, ab.length + bb.length);
        System.arraycopy(bb, 0, input, ab.length, bb.length);
        byte[] rust = roundTrip("android.os.Bundle", input, MODE_PUT_ALL);
        if (rust == null) {
            result(false, name, "rust: " + lastError());
            return;
        }
        byte[] java = marshal(merged);
        if (!Arrays.equals(java, rust)) {
            result(false, name, "rust bytes differ from java's at byte " + firstDiff(java, rust) + " (" + rust.length + " vs " + java.length + ")");
            return;
        }
        boolean ok;
        try {
            ok = Arrays.equals(java, javaAgain(Bundle.CREATOR, rust));
        } catch (RuntimeException e) {
            result(false, name, "java cannot read rust's bytes: " + e);
            return;
        }
        result(ok, name, ok ? java.length + " bytes, rust putAll == java putAll, byte-equal" : "java re-encodes rust's bytes differently");
    }

    /// java.lang.CharSequence as AIDL passes it (TextUtils.writeToParcel); Java reads Rust's bytes back with TextUtils.CHAR_SEQUENCE_CREATOR.
    static void checkCharSequence(String name, String text) {
        Parcel parcel = Parcel.obtain();
        TextUtils.writeToParcel(text, parcel, 0);
        byte[] java = parcel.marshall();
        parcel.recycle();
        byte[] rust = roundTrip("java.lang.CharSequence", java, MODE_PLAIN);
        if (rust == null) {
            result(false, name, "rust: " + lastError());
            return;
        }
        if (!Arrays.equals(java, rust)) {
            result(false, name, "rust bytes differ from java's at byte " + firstDiff(java, rust) + " (" + rust.length + " vs " + java.length + ")");
            return;
        }
        Parcel in = Parcel.obtain();
        in.unmarshall(rust, 0, rust.length);
        in.setDataPosition(0);
        CharSequence back = TextUtils.CHAR_SEQUENCE_CREATOR.createFromParcel(in);
        boolean consumed = in.dataPosition() == rust.length;
        in.recycle();
        boolean ok = consumed && back != null && text.equals(back.toString());
        result(ok, name, ok ? java.length + " bytes, java -> rust byte-equal, java reads rust's text back equal" : "java reads rust's bytes as " + back + " (consumed " + consumed + ")");
    }

    /// Captures the map span of the notifyDexLoad transaction the generated IPackageManager Proxy sends (after token + package name, before the ISA).
    static class DexLoadCapture extends Binder {
        byte[] map;

        @Override
        protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) {
            data.enforceInterface("android.content.pm.IPackageManager");
            data.readString();
            int start = data.dataPosition();
            readTypedStringMap(data);
            map = Arrays.copyOfRange(data.marshall(), start, data.dataPosition());
            return true;
        }
    }

    /// The generated Stub's read of `in Map<String, String>`: size (negative = null), then readString key / value per entry.
    static HashMap<String, String> readTypedStringMap(Parcel p) {
        int n = p.readInt();
        HashMap<String, String> m = n < 0 ? null : new HashMap<>();
        for (int i = 0; i < n; i++) {
            String k = p.readString();
            m.put(k, p.readString());
        }
        return m;
    }

    /// Captures the raw `in Map batchedNoteOps` of an IAppOpsService.noteOperationsInBatch transaction (its only argument) as a parcel of its own: binders stay objects (appendFrom).
    static class RawMapCapture extends Binder {
        Parcel map;

        @Override
        protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) {
            data.enforceInterface("com.android.internal.app.IAppOpsService");
            int start = data.dataPosition();
            map = Parcel.obtain();
            map.appendFrom(data, start, data.dataAvail());
            map.setDataPosition(0);
            return true;
        }
    }

    /// java.util.Map as AIDL's raw `in Map` carries it (Parcel.writeMap, tagged values): the parcel comes from the real generated IAppOpsService Proxy, whose raw Map parameter takes any value,
    /// as bindApplication's `services` does; Rust copies it (binders travel), Java reads the copy back the generated Stub's way (readHashMap) and gets the same keys, strings and binder objects.
    static void checkRawMap(String name, Map<String, Object> m) {
        RawMapCapture capture = new RawMapCapture();
        try {
            com.android.internal.app.IAppOpsService.Stub.asInterface(capture).noteOperationsInBatch(m);
        } catch (Exception e) {
            result(false, name, "generated proxy: " + e);
            return;
        }
        Parcel in = capture.map;
        Parcel out = Parcel.obtain();
        if (roundTripParcel("java.util.Map", in, out) != 0) {
            result(false, name, "rust: " + lastError());
            return;
        }
        boolean sized = out.dataSize() == in.dataSize();
        out.setDataPosition(0);
        HashMap<Object, Object> back = out.readHashMap(null);
        boolean consumed = out.dataPosition() == out.dataSize();
        boolean same = (m == null) == (back == null) && (m == null || m.size() == back.size());
        for (Map.Entry<String, Object> e : m == null ? Map.<String, Object>of().entrySet() : m.entrySet()) {
            // a binder must come back as the same object (identity), a string equal
            same = same && back.containsKey(e.getKey()) && (e.getValue() instanceof IBinder ? back.get(e.getKey()) == e.getValue() : Objects.equals(e.getValue(), back.get(e.getKey())));
        }
        boolean ok = sized && consumed && same;
        result(ok, name, ok ? in.dataSize() + " bytes, java -> rust -> java, binders identical" : "sizes " + in.dataSize() + "/" + out.dataSize() + ", consumed " + consumed + ", read back " + back);
        in.recycle();
        out.recycle();
    }

    /// java.util.Map as AIDL's typed `in Map<String, String>` carries it: the bytes come from the real generated IPackageManager Proxy (notifyDexLoad), so the codec is checked against the
    /// AIDL compiler's output, not a hand-written writer; Java reads Rust's bytes back the generated Stub's way.
    static void checkMap(String name, Map<String, String> m) {
        DexLoadCapture capture = new DexLoadCapture();
        try {
            IPackageManager.Stub.asInterface(capture).notifyDexLoad("com.example.app", m, "x86_64");
        } catch (Exception e) {
            result(false, name, "generated proxy: " + e);
            return;
        }
        byte[] java = capture.map;
        byte[] rust = roundTrip("java.util.TypedMap", java, MODE_PLAIN);
        if (rust == null) {
            result(false, name, "rust: " + lastError());
            return;
        }
        if (!Arrays.equals(java, rust)) {
            result(false, name, "rust bytes differ from java's at byte " + firstDiff(java, rust) + " (" + rust.length + " vs " + java.length + ")");
            return;
        }
        Parcel in = Parcel.obtain();
        in.unmarshall(rust, 0, rust.length);
        in.setDataPosition(0);
        HashMap<String, String> back = readTypedStringMap(in);
        boolean consumed = in.dataPosition() == rust.length;
        in.recycle();
        boolean ok = consumed && Objects.equals(m, back);
        result(ok, name, ok ? java.length + " bytes, java -> rust byte-equal, java reads rust's map back equal" : "java reads rust's bytes as " + back + " (consumed " + consumed + ")");
    }

    /// Captures the `in List trustedInstallers` bytes of a requestPackageChecksums transaction (the arguments before it: String, boolean, int, int).
    static class ChecksumsCapture extends Binder {
        byte[] list;

        @Override
        protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) {
            data.enforceInterface("android.content.pm.IPackageManager");
            data.readString();
            data.readBoolean();
            data.readInt();
            data.readInt();
            int start = data.dataPosition();
            data.readArrayList(null, Object.class);
            list = Arrays.copyOfRange(data.marshall(), start, data.dataPosition());
            return true;
        }
    }

    /// java.util.List as AIDL's raw `in List` carries it (Parcel.writeList): bytes from the real generated IPackageManager Proxy (requestPackageChecksums, the encoded certificates
    /// ApplicationPackageManager.encodeCertificates sends: byte[] elements, null for TRUST_ALL); Java reads Rust's bytes back with readArrayList, as the Stub does.
    static void checkList(String name, List<byte[]> l) {
        ChecksumsCapture capture = new ChecksumsCapture();
        try {
            IPackageManager.Stub.asInterface(capture).requestPackageChecksums("com.example.app", false, 0, 0, l, null, 0);
        } catch (Exception e) {
            result(false, name, "generated proxy: " + e);
            return;
        }
        byte[] java = capture.list;
        byte[] rust = roundTrip("java.util.List", java, MODE_PLAIN);
        if (rust == null) {
            result(false, name, "rust: " + lastError());
            return;
        }
        if (!Arrays.equals(java, rust)) {
            result(false, name, "rust bytes differ from java's at byte " + firstDiff(java, rust) + " (" + rust.length + " vs " + java.length + ")");
            return;
        }
        Parcel in = Parcel.obtain();
        in.unmarshall(rust, 0, rust.length);
        in.setDataPosition(0);
        List<?> back = in.readArrayList(null, Object.class);
        boolean consumed = in.dataPosition() == rust.length;
        in.recycle();
        boolean same = (l == null) == (back == null);
        for (int i = 0; same && l != null && i < l.size(); i++) {
            same = back.size() == l.size() && (l.get(i) == null ? back.get(i) == null : back.get(i) instanceof byte[] && Arrays.equals(l.get(i), (byte[]) back.get(i)));
        }
        boolean ok = consumed && same;
        result(ok, name, ok ? java.length + " bytes, java -> rust byte-equal, java reads rust's list back equal" : "java reads rust's bytes as " + back + " (consumed " + consumed + ")");
    }

    static void selfTests(Configuration config, Intent intent, Bundle entries) {
        byte[] bytes = marshal(config);
        byte[] corrupt = roundTrip("android.content.res.Configuration", bytes, MODE_CORRUPT);
        result(corrupt != null && !Arrays.equals(bytes, corrupt), "self-test:corrupt", "a corrupted encoding differs from java's bytes");
        byte[] wrong = roundTrip("android.content.res.CompatibilityInfo", bytes, MODE_PLAIN);
        result(wrong == null && lastError().contains("stopped at byte"), "self-test:wrong-codec",
                "Configuration bytes through CompatibilityInfo's codec: " + (wrong == null ? lastError() : "accepted"));
        // ClipData is not modelled: refused, counted, and a line on stderr (xtask checks it)
        Intent clip = new Intent(intent);
        clip.setClipData(ClipData.newPlainText("label", "text"));
        byte[] refusedBytes = roundTrip("android.content.Intent", marshal(clip), MODE_PLAIN);
        String counters = refused();
        result(refusedBytes == null && counters.contains("android.content.Intent.clipData="), "self-test:refusal",
                "Intent ClipData refused and counted: " + counters.replace('\n', ' ').trim());
        // mHasIntent 2: Java writes 0 or 1 only (writeBoolean), so the codec refuses the value and names the field
        byte[] flag = marshal(entries);
        ByteBuffer.wrap(flag).order(ByteOrder.nativeOrder()).putInt(flag.length - 4, 2);
        byte[] badFlag = roundTrip("android.os.Bundle", flag, MODE_PLAIN);
        result(badFlag == null && refused().contains("android.os.Bundle.mHasIntent="), "self-test:bundle-flag",
                "mHasIntent 2: " + (badFlag == null ? lastError() : "accepted"));
        // the codec writes a descriptor, then reads it back from the parcel that holds the object (no Java bytes involved)
        byte[] fdSelf = roundTrip("java.io.FileDescriptor", new byte[0], MODE_FD_SELF);
        result(fdSelf != null, "self-test:fd-read",
                "descriptor written and read back by the codec: " + (fdSelf == null ? lastError() : "ok"));
    }
}
