// SPDX-License-Identifier: AGPL-3.0-or-later

package main

import (
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

// Storage paths are the pinned AOSP reader's (ConfigInfrastructure framework/java/android/os/flagging/AconfigPackage.java: MAP_PATH,
// BOOT_PATH; `<container>.package.map`, `.flag.map`, `.val`, `.info`), written here by hand, never taken from aconfig.go's table.
// One set per container over all its declarations, and file version 2 under RELEASE_FINGERPRINT_ACONFIG_PACKAGES: build/soong apex/builder.go buildAconfigFiles.

const aconfigStorageTree = `
aconfig_value_set { name: "vs", values: ["vals"] }
aconfig_values { name: "vals", package: "android.provider.flags", srcs: ["v.textproto"] }
aconfig_declarations_defaults { name: "in_configinfra", container: "com.android.configinfrastructure" }
aconfig_declarations { name: "cfg", package: "android.provider.flags", container: "com.android.configinfrastructure", srcs: ["f.aconfig"] }
aconfig_declarations { name: "boot", package: "com.android.server.deviceconfig", defaults: ["in_configinfra"], srcs: ["b.aconfig"] }
aconfig_declarations { name: "sys", package: "com.example.flags", container: "system", srcs: ["s.aconfig"] }
`

func TestAconfigStorageShippedContainer(t *testing.T) {
	for _, tc := range []struct{ fingerprint, version string }{{"true", "2"}, {"", "1"}} {
		g := graphFor(t, map[string]string{"p/Android.bp": aconfigStorageTree, "p/f.aconfig": "", "p/b.aconfig": "", "p/s.aconfig": "", "p/v.textproto": ""})
		g.release = &Release{Name: "r", ValueSets: []string{"vs"}, flags: map[string]string{
			"RELEASE_ACONFIG_FLAG_DEFAULT_PERMISSION": "READ_WRITE", "RELEASE_ACONFIG_REQUIRE_ALL_READ_ONLY": "",
			"RELEASE_FINGERPRINT_ACONFIG_PACKAGES": tc.fingerprint,
		}}
		g.acfg = newAconfigGraph("/aconfig")
		g.aconfigStorage()
		if len(g.problems) != 0 {
			t.Fatalf("problems %v", g.problems)
		}
		ninja := g.acfg.ninja()
		boot := filepath.Join(g.out, "aconfig", "boot", "intermediate.pb")
		cfg := filepath.Join(g.out, "aconfig", "cfg", "intermediate.pb")
		const c = "com.android.configinfrastructure"
		files := []struct{ typ, rel string }{
			{"package_map", "maps/" + c + ".package.map"},
			{"flag_map", "maps/" + c + ".flag.map"},
			{"flag_val", "boot/" + c + ".val"},
			{"flag_info", "boot/" + c + ".info"},
		}
		for _, f := range files {
			out := filepath.Join(g.out, "gen", "aconfig-storage", f.rel)
			want := map[string]string{
				"":          "build " + esc(out) + ": aconfig_storage " + esc(boot) + " " + esc(cfg) + " | /aconfig",
				"container": c,
				"file":      f.typ,
				"version":   tc.version,
				"caches":    "--cache " + esc(boot) + " --cache " + esc(cfg),
			}
			if vars := ninjaEdgeVars(ninja, esc(out)); !reflect.DeepEqual(vars, want) {
				t.Errorf("%s edge %v, want %v", f.rel, vars, want)
			}
			if !strings.Contains(ninja, "\ndefault "+esc(out)+"\n") {
				t.Errorf("%s is not a default target", f.rel)
			}
		}
		if n := strings.Count(ninja, ": aconfig_storage "); n != len(files) {
			t.Errorf("%d storage edges, want %d (only the shipped container's):\n%s", n, len(files), ninja)
		}
	}
}
