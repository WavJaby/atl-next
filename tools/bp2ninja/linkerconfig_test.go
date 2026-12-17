// SPDX-License-Identifier: AGPL-3.0-or-later

package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// Expectations are the pinned AOSP sources', written here by hand: the run is system/linkerconfig rundiff.sh's (`linkerconfig -z -r <root> -t <dir>`),
// the isa dir rule is NBS android_api/linker/linker_translate_path.cpp (`$LIB/$ABI`), the dir names are system/libbase android-base/macros.h ABI_STRING.

const linkerconfigTree = `
cc_binary { name: "linkerconfig", host_supported: true, srcs: ["main.cc"] }
`

func linkerconfigGraph(t *testing.T, arch string, bits int) *Graph {
	t.Helper()
	cfg := Config{Arch: "x86_64", PointerBits: 64, NativeBridge: arch, NativeBridgeBits: bits}
	g := graphForCfg(t, cfg, map[string]string{"p/Android.bp": linkerconfigTree, "p/main.cc": ""})
	g.linkerconfig()
	if len(g.problems) != 0 {
		t.Fatalf("problems %v", g.problems)
	}
	return g
}

// ninjaCommand: the shell command ninja would run for the edge whose build line starts with `build <out>`, `$$` unescaped.
func ninjaCommand(t *testing.T, ninja, out string) string {
	t.Helper()
	vars := ninjaEdgeVars(ninja, esc(out))
	if vars == nil {
		t.Fatalf("no edge for %s in:\n%s", out, ninja)
	}
	line := strings.TrimPrefix(vars[""], "build ")
	outs, rest, _ := strings.Cut(line, ": ")
	fields := strings.Fields(rest)
	rule := fields[0]
	var in []string
	for _, f := range fields[1:] {
		if f == "|" || f == "||" {
			break
		}
		in = append(in, f)
	}
	_, body, ok := strings.Cut(ninja, "rule "+rule+"\n  command = ")
	if !ok {
		t.Fatalf("no rule %s in:\n%s", rule, ninja)
	}
	command, _, _ := strings.Cut(body, "\n")
	vars["in"], vars["out"] = strings.Join(in, " "), outs
	return os.Expand(command, func(k string) string {
		if k == "$" {
			return "$"
		}
		v, ok := vars[k]
		if !ok {
			t.Fatalf("rule %s: no value for $%s", rule, k)
		}
		return v
	})
}

func TestLinkerconfigGoalEdges(t *testing.T) {
	g := linkerconfigGraph(t, "arm64", 64)
	ninja := g.linkerconfigNinja()
	gen := filepath.Join(g.out, "nb", "arm64", "atl-linkerconfig")
	// the host (BuildOSTarget) variant of the module, not a native bridge one
	tool := filepath.Join(g.out, "host", "linkerconfig", "linkerconfig")
	ld, apex, own := filepath.Join(gen, "ld.config.txt"), filepath.Join(gen, "apex.libraries.config.txt"), filepath.Join(gen, "ld.config.arm64.txt")
	first := ninjaEdgeVars(ninja, esc(ld))
	if want := "build " + esc(ld) + " " + esc(apex) + ": linkerconfig_gen | " + esc(tool); first[""] != want {
		t.Errorf("generator edge %q, want %q", first[""], want)
	}
	second := ninjaEdgeVars(ninja, esc(own))
	if want := "build " + esc(own) + ": linkerconfig_abi " + esc(ld); second[""] != want {
		t.Errorf("rewrite edge %q, want %q", second[""], want)
	}
	for _, out := range []string{ld, apex, own} {
		if !strings.Contains(ninja, "\ndefault "+esc(ld)+" "+esc(apex)+"\n") && out != own || !strings.Contains(ninja, "\ndefault "+esc(own)+"\n") && out == own {
			t.Errorf("%s is not a default target:\n%s", out, ninja)
		}
	}
	if n := strings.Count(ninja, "\nbuild "); n != 2 {
		t.Errorf("%d edges, want 2:\n%s", n, ninja)
	}
}

// The generator edge run with a recording stand-in for the tool: a fresh root holding exactly the partition dirs, and rundiff.sh's arguments, no -v / -p / --strict.
func TestLinkerconfigGoalRun(t *testing.T) {
	g := linkerconfigGraph(t, "arm64", 64)
	gen := filepath.Join(g.out, "nb", "arm64", "atl-linkerconfig")
	command := ninjaCommand(t, g.linkerconfigNinja(), filepath.Join(gen, "ld.config.txt"))
	tool := filepath.Join(g.out, "host", "linkerconfig", "linkerconfig")
	args := filepath.Join(t.TempDir(), "args")
	for path, body := range map[string]string{
		tool: "#!/bin/sh\nprintf '%s\\n' \"$@\" > " + args + "\n",
		// left by an earlier run: the root is recreated
		filepath.Join(gen, "root", "apex", "stale", "apex_manifest.pb"): "",
	} {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if out, err := exec.Command("sh", "-c", command).CombinedOutput(); err != nil {
		t.Fatalf("%s: %v\n%s", command, err, out)
	}
	root := filepath.Join(gen, "root")
	got, err := os.ReadFile(args)
	if err != nil {
		t.Fatal(err)
	}
	if want := "-z\n-r\n" + root + "\n-t\n" + gen + "\n"; string(got) != want {
		t.Errorf("tool args %q, want %q", got, want)
	}
	var tree []string
	err = filepath.Walk(root, func(path string, info os.FileInfo, err error) error {
		if err != nil {
			return err
		}
		if !info.IsDir() {
			t.Errorf("root holds file %s", path)
		}
		rel, err := filepath.Rel(root, path)
		tree = append(tree, rel)
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	if got, want := strings.Join(tree, " "), ". apex odm product system system/etc system_ext vendor"; got != want {
		t.Errorf("root dirs %q, want %q", got, want)
	}
}

func TestLinkerconfigIsaRewrite(t *testing.T) {
	g := linkerconfigGraph(t, "arm64", 64)
	gen := filepath.Join(g.out, "nb", "arm64", "atl-linkerconfig")
	in, out := filepath.Join(gen, "ld.config.txt"), filepath.Join(gen, "ld.config.arm64.txt")
	command := ninjaCommand(t, g.linkerconfigNinja(), out)
	lines := []struct{ in, want string }{
		{"dir.system = /system/bin/", "dir.system = /system/bin/"},
		{"namespace.default.search.paths = /system/${LIB}", "namespace.default.search.paths = /system/${LIB}/arm64"},
		{"namespace.sphal.search.paths += /vendor/${LIB}/hw", "namespace.sphal.search.paths += /vendor/${LIB}/arm64/hw"},
		{"namespace.default.asan.search.paths += /data/asan/system/${LIB}", "namespace.default.asan.search.paths += /data/asan/system/${LIB}/arm64"},
		{"namespace.default.permitted.paths += /apex/com.android.runtime/${LIB}/bionic", "namespace.default.permitted.paths += /apex/com.android.runtime/${LIB}/arm64/bionic"},
		{"namespace.default.permitted.paths += /system/framework", "namespace.default.permitted.paths += /system/framework"},
		{"namespace.x.search.paths = /a/${LIB}:/b/${LIB}", "namespace.x.search.paths = /a/${LIB}/arm64:/b/${LIB}/arm64"},
	}
	var input, want strings.Builder
	for _, l := range lines {
		input.WriteString(l.in + "\n")
		want.WriteString(l.want + "\n")
	}
	if err := os.MkdirAll(gen, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(in, []byte(input.String()), 0o644); err != nil {
		t.Fatal(err)
	}
	if o, err := exec.Command("sh", "-c", command).CombinedOutput(); err != nil {
		t.Fatalf("%s: %v\n%s", command, err, o)
	}
	got, err := os.ReadFile(out)
	if err != nil {
		t.Fatal(err)
	}
	if string(got) != want.String() {
		t.Errorf("rewritten:\n%s\nwant:\n%s", got, want.String())
	}
}

// Each guest's file name and isa dir are its ABI_STRING, the name its bionic linker looks for (linker.cpp get_ld_config_file_path).
func TestLinkerconfigIsaNames(t *testing.T) {
	for _, tc := range []struct {
		arch      string
		bits      int
		abiString string
	}{{"arm", 32, "arm"}, {"arm64", 64, "arm64"}, {"riscv64", 64, "riscv64"}, {"x86", 32, "x86"}, {"x86_64", 64, "x86_64"}} {
		g := linkerconfigGraph(t, tc.arch, tc.bits)
		own := filepath.Join(g.out, "nb", tc.arch, "atl-linkerconfig", "ld.config."+tc.abiString+".txt")
		command := ninjaCommand(t, g.linkerconfigNinja(), own)
		if !strings.Contains(command, "/${LIB}/"+tc.abiString+"#") {
			t.Errorf("%s: rewrite %q lacks isa dir %s", tc.arch, command, tc.abiString)
		}
	}
}

func TestLinkerconfigGoalNeedsNativeBridge(t *testing.T) {
	g := graphFor(t, map[string]string{"p/Android.bp": linkerconfigTree, "p/main.cc": ""})
	g.linkerconfig()
	if !g.hasProblem("atl-linkerconfig: no -native-bridge side") {
		t.Errorf("problems %v", g.problems)
	}
	if ninja := g.linkerconfigNinja(); ninja != "" {
		t.Errorf("edges without -native-bridge:\n%s", ninja)
	}
}
