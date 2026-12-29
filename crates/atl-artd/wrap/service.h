// SPDX-License-Identifier: AGPL-3.0-or-later
// Forwards to AOSP art::artd::Artd (IArtd.aidl). Type adaptation only; the policy is the caller's.
#pragma once

#include <memory>

#include "artd.h"
#include "rust/cxx.h"

namespace atl::artd {

class Service {
 public:
  std::shared_ptr<art::artd::Artd> artd;
};

struct Dex;
struct ProfileRef;
struct Compile;
struct Needed;
struct Compiled;
struct Merged;
struct Rewritten;
enum class RewriteSource : std::uint8_t;

std::unique_ptr<Service> make_service();

// Each returns the failed status as text, empty on success (AOSP builds without exceptions).
rust::String get_dexopt_needed(const Service& service, const Dex& target, Needed& out);
rust::String dexopt(const Service& service, const Compile& args, Compiled& out);
rust::String merge_profiles(const Service& service, rust::Str dex, rust::Str package,
                            const ProfileRef& base, Merged& out);
rust::String rewrite_profile(const Service& service, rust::Str dex, rust::Str package,
                             RewriteSource source, Rewritten& out);
rust::String profile_usable(const Service& service, rust::Str dex, rust::Str package, bool& usable);
rust::String commit_profile(const Service& service, rust::Str dex, rust::Str package,
                            rust::Str id);

}  // namespace atl::artd
