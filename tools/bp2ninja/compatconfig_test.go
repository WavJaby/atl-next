// SPDX-License-Identifier: AGPL-3.0-or-later

package main

import (
	"path/filepath"
	"strings"
	"testing"
)

// A config is built for a src on the boot classpath: a boot jar, a static lib of one, or when an APEX with a boot jar names it in compat_configs (libcore's core-all). One neither holds nor names is not, nor is an app's.
func TestCompatConfigBootClasspathOnly(t *testing.T) {
	lib := func(name, more string) string {
		return `java_library { name: "` + name + `", srcs: ["J.java"], sdk_version: "none", system_modules: "none", ` + more + ` }
platform_compat_config { name: "` + name + `-config", src: ":` + name + `" }
`
	}
	g := javaTestGraph(t, map[string]string{
		artBootJarsMk:                      "ART_APEX_JARS := com.android.art:core-oj\n",
		productBootJarsMk:                  "PRODUCT_BOOT_JARS := $(ART_APEX_JARS) framework\nPRODUCT_APEX_BOOT_JARS := com.android.i18n:core-icu4j\n",
		productConfigMk:                    "PRODUCT_APEX_BOOT_JARS := $(filter-out com.android.i18n:core-icu4j,$(PRODUCT_APEX_BOOT_JARS))\n",
		bootclasspathBpDir + "/Android.bp": `platform_bootclasspath { name: "platform-bootclasspath" }`,
		"j/Android.bp": lib("core-all", "") + lib("core-oj", "") + lib("pre-jarjar", "") + lib("framework", `static_libs: ["pre-jarjar"]`) +
			lib("core-icu4j", "") + lib("services", `libs: ["framework"]`),
		"a/Android.bp": `apex { name: "com.android.art", compat_configs: ["core-all-config", "media-config"] } apex { name: "com.android.i18n" }`,
		"m/Android.bp": `android_app { name: "Media" } platform_compat_config { name: "media-config", src: ":Media" }`,
		"j/J.java":     "",
		"t/Android.bp": `python_binary_host { name: "process-compat-config", main: "p.py", srcs: ["p.py"] }`,
		"t/p.py":       "",
	}, nil)
	g.release = &Release{flags: map[string]string{"RELEASE_TARGET_JAVA_21": ""}}
	if err := g.compatConfig(); err != nil {
		t.Fatal(err)
	}
	for _, p := range g.problems {
		if strings.HasPrefix(p, "goal ") {
			t.Error(p)
		}
	}
	ninja := g.java.b.String()
	for _, name := range []string{"core-all", "core-oj", "pre-jarjar", "framework", "core-icu4j"} {
		out := filepath.Join(g.out, "gen", "compatconfig", name+"-config.xml")
		if e := ninjaEdgeVars(ninja, out); e == nil || e["script"] != esc(g.abs("t/p.py")) {
			t.Errorf("%s: edge %v; problems %v", name, e, g.problems)
		}
	}
	if strings.Contains(ninja, "media-config.xml") {
		t.Error("an app's config is built")
	}
	if strings.Contains(ninja, "services-config.xml") {
		t.Error("services is on no boot classpath but its config is built")
	}
}
