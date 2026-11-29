// SPDX-License-Identifier: MIT

package main

import (
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

// Storage paths are the pinned AOSP reader's (ConfigInfrastructure framework/java/android/os/flagging/AconfigPackage.java: MAP_PATH,
// BOOT_PATH; `<container>.package.map`, `.flag.map`, `.val`, `.info`), written here by hand, never taken from aconfig.go's table.

const aconfigStorageTree = `
aconfig_value_set { name: "vs", values: ["vals"] }
aconfig_values { name: "vals", package: "android.provider.flags", srcs: ["v.textproto"] }
aconfig_declarations { name: "cfg", package: "android.provider.flags", container: "com.android.configinfrastructure", srcs: ["f.aconfig"] }
aconfig_declarations { name: "sys", package: "com.example.flags", container: "system", srcs: ["s.aconfig"] }
`

func TestAconfigStorageShippedContainer(t *testing.T) {
	g := graphFor(t, map[string]string{"p/Android.bp": aconfigStorageTree, "p/f.aconfig": "", "p/s.aconfig": "", "p/v.textproto": ""})
	g.release = &Release{Name: "r", ValueSets: []string{"vs"}, flags: map[string]string{
		"RELEASE_ACONFIG_FLAG_DEFAULT_PERMISSION": "READ_WRITE", "RELEASE_ACONFIG_REQUIRE_ALL_READ_ONLY": "",
	}}
	g.acfg = newAconfigGraph("/aconfig")
	g.aconfigDeclarations("cfg", "t")
	g.aconfigDeclarations("sys", "t")
	ninja := g.acfg.ninja()
	cache := filepath.Join(g.out, "aconfig", "cfg", "intermediate.pb")
	const c = "com.android.configinfrastructure"
	files := []struct{ typ, rel string }{
		{"package_map", "maps/" + c + ".package.map"},
		{"flag_map", "maps/" + c + ".flag.map"},
		{"flag_val", "boot/" + c + ".val"},
		{"flag_info", "boot/" + c + ".info"},
	}
	for _, f := range files {
		out := filepath.Join(g.out, "aconfig", "cfg", "storage", f.rel)
		want := map[string]string{
			"":          "build " + esc(out) + ": aconfig_storage " + esc(cache) + " | /aconfig",
			"container": c,
			"file":      f.typ,
		}
		if vars := ninjaEdgeVars(ninja, esc(out)); !reflect.DeepEqual(vars, want) {
			t.Errorf("%s edge %v, want %v", f.rel, vars, want)
		}
	}
	if n := strings.Count(ninja, ": aconfig_storage "); n != len(files) {
		t.Errorf("%d storage edges, want %d (only the shipped container's):\n%s", n, len(files), ninja)
	}
}
