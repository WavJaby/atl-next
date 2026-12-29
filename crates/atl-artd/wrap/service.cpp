// SPDX-License-Identifier: AGPL-3.0-or-later
#include "wrap/service.h"

#include <optional>
#include <string>

#include "aidl/com/android/server/art/DexoptTrigger.h"
#include "atl-artd/src/main.rs.h"
#include "base/mem_map.h"

namespace atl::artd {
namespace {

using namespace ::aidl::com::android::server::art;

std::string str(rust::Str s) { return std::string(s.data(), s.size()); }
std::string str(const rust::String& s) { return std::string(s.data(), s.size()); }

// cxx.cc is built against another libstdc++: no rust::String(std::string)
rust::String text(const std::string& s) { return rust::String(s.data(), s.size()); }

#define CHECK_STATUS(call)                                   \
  do {                                                       \
    ndk::ScopedAStatus status_ = (call);                     \
    if (!status_.isOk()) return text(status_.getDescription()); \
  } while (false)

// uid/gid -1: the files stay the caller's. Readable by the app (another uid under the sandbox).
FsPermission permission(bool dir) {
  FsPermission p;
  p.uid = -1;
  p.gid = -1;
  p.isOtherReadable = true;
  p.isOtherExecutable = dir;
  return p;
}

// AOSP PrimaryDexUtils.getProfileName: base.apk -> "primary", split_<name>.apk -> "<name>.split"
std::string profile_name(rust::Str dex) {
  const std::string path = str(dex);
  std::string file = path.substr(path.rfind('/') + 1);
  if (file.rfind("split_", 0) == 0 && file.size() > 10) {
    return file.substr(6, file.size() - 10) + ".split";
  }
  return "primary";
}

ProfilePath::PrimaryRefProfilePath ref_path(const std::string& package, rust::Str dex) {
  ProfilePath::PrimaryRefProfilePath p;
  p.packageName = package;
  p.profileName = profile_name(dex);
  p.isPreReboot = false;
  return p;
}

ProfilePath::WritableProfilePath writable(const std::string& package, rust::Str dex) {
  return ProfilePath::WritableProfilePath::make<ProfilePath::WritableProfilePath::forPrimary>(
      ref_path(package, dex));
}

ProfilePath::TmpProfilePath tmp_path(const std::string& package, rust::Str dex,
                                     const std::string& id) {
  ProfilePath::TmpProfilePath p;
  p.finalPath = writable(package, dex);
  p.id = id;
  return p;
}

std::optional<ProfilePath> profile_path(const ProfileRef& profile, rust::Str dex) {
  switch (profile.kind) {
    case ProfileKind::Ref:
      return ProfilePath::make<ProfilePath::primaryRefProfilePath>(
          ref_path(str(profile.package), dex));
    case ProfileKind::Tmp:
      return ProfilePath::make<ProfilePath::tmpProfilePath>(
          tmp_path(str(profile.package), dex, str(profile.id)));
    default:
      return std::nullopt;
  }
}

ProfilePath metadata_path(rust::Str dex) {
  DexMetadataPath p;
  p.dexPath = str(dex);
  return ProfilePath::make<ProfilePath::dexMetadataPath>(p);
}

OutputProfile output_profile(rust::Str package, rust::Str dex) {
  OutputProfile out;
  out.profilePath.finalPath = writable(str(package), dex);
  out.fsPermission = permission(false);
  return out;
}

ArtifactsPath artifacts(const Dex& target) {
  ArtifactsPath p;
  p.dexPath = str(target.dex);
  p.isa = str(target.isa);
  p.isInDalvikCache = false;
  return p;
}

}  // namespace

std::unique_ptr<Service> make_service() {
  // Artd::Start does it, next to the service registration that is left out here
  art::MemMap::Init();
  auto service = std::make_unique<Service>();
  // default SystemProperties: every setting comes from the property area, as in an app process
  service->artd = ndk::SharedRefBase::make<art::artd::Artd>(art::artd::Options{});
  return service;
}

rust::String get_dexopt_needed(const Service& service, const Dex& target, Needed& out) {
  // AOSP Dexopter's triggers for a compile that is not forced
  const int32_t triggers = static_cast<int32_t>(DexoptTrigger::COMPILER_FILTER_IS_BETTER) |
                           static_cast<int32_t>(DexoptTrigger::PRIMARY_BOOT_IMAGE_BECOMES_USABLE) |
                           static_cast<int32_t>(DexoptTrigger::NEED_EXTRACTION);
  GetDexoptNeededResult r;
  CHECK_STATUS(service.artd->getDexoptNeeded(str(target.dex), str(target.isa), str(target.context),
                                             str(target.filter), triggers, &r));
  out.needed = r.isDexoptNeeded;
  out.vdex_usable = r.isVdexUsable;
  out.location = static_cast<int32_t>(r.artifactsLocation);
  out.has_dex_code = r.hasDexCode;
  return rust::String();
}

rust::String dexopt(const Service& service, const Compile& args, Compiled& out) {
  const Dex& target = args.target;
  OutputArtifacts output;
  output.artifactsPath = artifacts(target);
  output.permissionSettings.dirFsPermission = permission(true);
  output.permissionSettings.fileFsPermission = permission(false);
  std::optional<VdexPath> input_vdex;
  if (args.input_vdex) {
    input_vdex = VdexPath::make<VdexPath::artifactsPath>(artifacts(target));
  }
  std::optional<DexMetadataPath> dm;
  if (args.dm) {
    DexMetadataPath p;
    p.dexPath = str(target.dex);
    dm = p;
  }
  DexoptOptions options;
  options.compilationReason = str(args.reason);
  options.targetSdkVersion = args.target_sdk;
  options.debuggable = args.debuggable;
  options.generateAppImage = args.app_image;
  // apps only: a platform package is never compiled here
  options.hiddenApiPolicyEnabled = true;
  std::shared_ptr<IArtdCancellationSignal> signal;
  CHECK_STATUS(service.artd->createCancellationSignal(&signal));
  ArtdDexoptResult r;
  CHECK_STATUS(service.artd->dexopt(
      output, str(target.dex), str(target.isa), str(target.context), str(target.filter),
      profile_path(args.profile, target.dex), input_vdex, dm,
      args.background ? PriorityClass::BACKGROUND : PriorityClass::INTERACTIVE, options, signal,
      &r));
  out.cancelled = r.cancelled;
  out.wall_ms = r.wallTimeMs;
  out.cpu_ms = r.cpuTimeMs;
  out.size = r.sizeBytes;
  out.size_before = r.sizeBeforeBytes;
  return rust::String();
}

rust::String merge_profiles(const Service& service, rust::Str dex, rust::Str package,
                            const ProfileRef& base, Merged& out) {
  ProfilePath::PrimaryCurProfilePath cur;
  cur.userId = 0;
  cur.packageName = str(package);
  cur.profileName = profile_name(dex);
  OutputProfile output = output_profile(package, dex);
  bool merged = false;
  CHECK_STATUS(service.artd->mergeProfiles(
      {ProfilePath::make<ProfilePath::primaryCurProfilePath>(cur)}, profile_path(base, dex), &output,
      {str(dex)}, MergeProfileOptions{}, &merged));
  if (merged) out.id = text(output.profilePath.id);
  return rust::String();
}

rust::String rewrite_profile(const Service& service, rust::Str dex, rust::Str package,
                             RewriteSource source, Rewritten& out) {
  OutputProfile output = output_profile(package, dex);
  CopyAndRewriteProfileResult r;
  if (source == RewriteSource::Embedded) {
    CHECK_STATUS(service.artd->copyAndRewriteEmbeddedProfile(&output, str(dex), &r));
  } else {
    ProfilePath from = source == RewriteSource::Dm
                           ? metadata_path(dex)
                           : ProfilePath::make<ProfilePath::primaryRefProfilePath>(
                                 ref_path(str(package), dex));
    CHECK_STATUS(service.artd->copyAndRewriteProfile(from, &output, str(dex), &r));
  }
  out.status = static_cast<int32_t>(r.status);
  out.message = text(r.errorMsg);
  if (r.status == CopyAndRewriteProfileResult::Status::SUCCESS) {
    out.id = text(output.profilePath.id);
  }
  return rust::String();
}

rust::String profile_usable(const Service& service, rust::Str dex, rust::Str package, bool& usable) {
  CHECK_STATUS(service.artd->isProfileUsable(
      ProfilePath::make<ProfilePath::primaryRefProfilePath>(ref_path(str(package), dex)), str(dex),
      &usable));
  return rust::String();
}

rust::String commit_profile(const Service& service, rust::Str dex, rust::Str package,
                            rust::Str id) {
  CHECK_STATUS(service.artd->commitTmpProfile(tmp_path(str(package), dex, str(id))));
  return rust::String();
}

}  // namespace atl::artd
