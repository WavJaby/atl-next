// SPDX-License-Identifier: AGPL-3.0-or-later

package main

import (
	"fmt"
	"path/filepath"
	"strings"
)

// buildPropFile: the generated build.prop under -out, built whenever a release config is given (-release). The property service (crate atl-property-service) loads it.
// buildPropInFile: everything but the build number, written by the conversion; buildNumberFile: the build number (Soong's BUILD_NUMBER), one line, written by the caller (xtask native) before ninja runs.
// A ninja edge joins them (buildPropNinja): the number changes every commit, and as a converter input it would rerun the whole conversion each time.
const (
	buildPropFile   = "gen/build.prop"
	buildPropInFile = "gen/build.prop.in"
	buildNumberFile = "build-number"
)

// buildPropNinja: the edge writing buildPropFile under out = buildPropInFile + `ro.build.version.incremental=<build number>` (gen_build_prop.py:199 `{BuildNumber}`), a default; an empty number fails the edge.
// restat: an unchanged build.prop keeps its mtime.
func buildPropNinja(out string) string {
	number := esc(filepath.Join(out, buildNumberFile))
	prop := esc(filepath.Join(out, buildPropFile))
	return fmt.Sprintf(`rule buildprop
  command = n=$$(cat $number) && test -n "$$n" && { cat $in && printf 'ro.build.version.incremental=%%s\n' "$$n"; } > $out.tmp && %s
  restat = 1
  description = build.prop
build %s: buildprop %s | %s
  number = %s
default %s
`, commitIfChanged, prop, esc(filepath.Join(out, buildPropInFile)), number, number, prop)
}

// buildVariant: the build variant ATL builds (gen_build_prop.py BuildVariant). Only `user` is implemented: buildProp's variant block is its user branch, and no userdebug/eng code exists without a consumer.
// A release build: ATL is daily-use desktop software. ART doubles its thread-suspend timeouts on "user" (art/runtime/thread_list.cc WaitForSuspendBarrier); Build.TYPE; init's fingerprint.
const buildVariant = "user"

// buildProp: the properties AOSP's build.prop takes from the release config and the tree, in build.prop format (`name=value` lines, `#` comments), as gen_build_prop.py prints them.
//   - ro.build.id: build/make/core/build_id.mk BUILD_ID (version_util.mk; gen_build_prop.py `ro.build.id?=`; init's fingerprint takes it).
//   - ro.build.display.id: gen_build_prop.py:193-195 user-build rule `<BuildId> <BuildKeys>` (DisplayBuildNumber unset: ATL numbers no builds); BuildKeys as ro.build.tags below. The non-user branch (BuildDesc) does not apply: ro.build.type is buildVariant (user, below).
//     The keys suffix is dropped only by the release re-sign (sign_target_files_apks.py:1194-1199, "JWR66N dev-keys" -> "JWR66N"); ATL has no re-sign step, so the suffix stays.
//   - ro.build.version.*: gen_build_prop.py lines 200-212 from Soong's product variables, which build/make/core/version_util.mk + soong_config.mk derive from release flags:
//     sdk = RELEASE_PLATFORM_SDK_VERSION; sdk_full = RELEASE_PLATFORM_SDK_VERSION_FULL, else "<sdk>.0", its major must equal sdk; preview_sdk = 0 when the codename is REL, else 1;
//     codename = RELEASE_PLATFORM_VERSION_CODENAME; all_codenames = RELEASE_PLATFORM_VERSION_ALL_CODENAMES as a list (add_json_csv: split on commas and blanks) joined by ","; known_codenames = RELEASE_PLATFORM_VERSION_KNOWN_CODENAMES;
//     release = RELEASE_PLATFORM_VERSION_LAST_STABLE; release_or_codename = PLATFORM_VERSION (last stable when REL, else the codename); release_or_preview_display = PLATFORM_DISPLAY_VERSION, which defaults to PLATFORM_VERSION; security_patch = RELEASE_PLATFORM_SECURITY_PATCH; min_supported_target_sdk = RELEASE_PLATFORM_MIN_SUPPORTED_TARGET_SDK_VERSION.
//   - ro.build.tags: gen_build_prop.py BuildVersionTags = BUILD_VERSION_TAGS (none in this product) + get_build_keys (buildKeys) of the product's DefaultAppCertificate, which is -keys' testkey.
//     release-keys is not a build's: AOSP's release re-sign (sign_target_files_apks) rewrites the tag, and ATL has no such step yet.
//   - the variant block (buildVariant = user): gen_build_prop.py:215 ro.build.type; :334-335 ro.secure, security.perf_harden; :339 ro.adb.secure (user only); :349 ro.allow.mock.location; :367 ro.debuggable (no target debugging).
//     adbd reads ro.boot.verifiedbootstate=orange (atl-property-service, unlocked) as unlocked and takes ro.adb.secure from here: without it adbd skips auth (adb.cpp:426). liblog and JniInvocation read ro.debuggable.
//   - Not written: preview_sdk_fingerprint (an md5 over the API files, not a release flag) and base_os (PRODUCT_BASE_OS, product config; empty without one, the same as unset to Build.VERSION.BASE_OS).
//   - Not here either: build.version.extensions.{r,s,t,u,v,b,ad_services} (derive_sdk at boot in AOSP; no ro. prefix). sdkExtensions (sdkext.go) derives them from the tree and the installed APEXes; run() appends them after the module evaluation.
func buildProp(r *Release, buildID, keys string) (string, error) {
	field := func(name string) string { return strings.Join(strings.Fields(r.Flag(name)), " ") }
	sdk := field("RELEASE_PLATFORM_SDK_VERSION")
	sdkFull := field("RELEASE_PLATFORM_SDK_VERSION_FULL")
	if sdkFull == "" {
		sdkFull = sdk + ".0"
	} else if major, _, _ := strings.Cut(sdkFull, "."); major != sdk {
		return "", fmt.Errorf("release %s: RELEASE_PLATFORM_SDK_VERSION_FULL %s: its major version must match RELEASE_PLATFORM_SDK_VERSION %s (version_util.mk)", r.Name, sdkFull, sdk)
	}
	codename := field("RELEASE_PLATFORM_VERSION_CODENAME")
	lastStable := field("RELEASE_PLATFORM_VERSION_LAST_STABLE")
	version, preview := codename, "1"
	if codename == "REL" {
		version, preview = lastStable, "0"
	}
	all := strings.FieldsFunc(r.Flag("RELEASE_PLATFORM_VERSION_ALL_CODENAMES"), func(c rune) bool {
		return c == ',' || c == ' ' || c == '\t' || c == '\n'
	})
	tags := buildKeys(defaultCert(keys)) // one derivation: ro.build.tags and the display ID's suffix
	props := [][2]string{
		{"ro.build.id", buildID},
		{"ro.build.display.id", buildID + " " + tags},
		{"ro.build.version.sdk", sdk},
		{"ro.build.version.sdk_full", sdkFull},
		{"ro.build.version.preview_sdk", preview},
		{"ro.build.version.codename", codename},
		{"ro.build.version.all_codenames", strings.Join(all, ",")},
		{"ro.build.version.known_codenames", field("RELEASE_PLATFORM_VERSION_KNOWN_CODENAMES")},
		{"ro.build.version.release", lastStable},
		{"ro.build.version.release_or_codename", version},
		{"ro.build.version.release_or_preview_display", version},
		{"ro.build.version.security_patch", field("RELEASE_PLATFORM_SECURITY_PATCH")},
		{"ro.build.version.min_supported_target_sdk", field("RELEASE_PLATFORM_MIN_SUPPORTED_TARGET_SDK_VERSION")},
		{"ro.build.tags", tags},
		// variant block, buildVariant = user (gen_build_prop.py line numbers in the doc above)
		{"ro.build.type", buildVariant},
		{"ro.secure", "1"},
		{"security.perf_harden", "1"},
		{"ro.adb.secure", "1"},
		{"ro.allow.mock.location", "0"},
		{"ro.debuggable", "0"},
	}
	var b strings.Builder
	fmt.Fprintf(&b, "# generated by bp2ninja from build/release (release config %s) and build/make/core/build_id.mk, do not edit\n", r.Name)
	for _, p := range props {
		if p[1] == "" {
			return "", fmt.Errorf("release %s: %s would be empty", r.Name, p[0])
		}
		fmt.Fprintf(&b, "%s=%s\n", p[0], p[1])
	}
	return b.String(), nil
}

// aospTestKeyDir: gen_build_prop.py TEST_KEY_DIR, AOSP's published keys (never used to sign here: any APK signed with them would be signed like the platform).
const aospTestKeyDir = "build/make/target/product/security"

// defaultCert is the product's DefaultAppCertificate (without extension) for the key set dir keys: its testkey; "" without a key set, as a product that sets none.
func defaultCert(keys string) string {
	if keys == "" {
		return ""
	}
	return filepath.Join(keys, defaultCertRole)
}

// buildKeys is gen_build_prop.py get_build_keys: test-keys for no default certificate or AOSP's own testKey path, else dev-keys.
func buildKeys(defaultCert string) string {
	if defaultCert == "" || defaultCert == filepath.Join(aospTestKeyDir, "testKey") {
		return "test-keys"
	}
	return "dev-keys"
}

// readBuildID: BUILD_ID of build/make/core/build_id.mk, the one assignment it holds.
func readBuildID(tree string) (string, error) {
	path := filepath.Join(tree, "build/make/core/build_id.mk")
	text, err := readFile(path)
	if err != nil {
		return "", err
	}
	for _, line := range strings.Split(string(text), "\n") {
		if id, ok := strings.CutPrefix(strings.TrimSpace(line), "BUILD_ID="); ok && id != "" {
			return id, nil
		}
	}
	return "", fmt.Errorf("%s: no BUILD_ID=", path)
}
