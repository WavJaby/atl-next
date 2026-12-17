// SPDX-License-Identifier: AGPL-3.0-or-later

package main

import (
	"slices"
	"strings"
	"testing"
)

// riscvCross: the riscv64 host's arches.toml clang and isa, and a stand-in for its deps.toml sysroot directory.
var riscvCross = HostCross{Target: "riscv64-linux-gnu", Sysroot: "/cache/sysroot/riscv64-sysroot/root", ISA: "rv64gc_zba_zbb"}

func TestHostCrossFlags(t *testing.T) {
	if got, want := riscvCross.compileFlags(), []string{"--target=riscv64-linux-gnu", "--sysroot=/cache/sysroot/riscv64-sysroot/root", "-march=rv64gc_zba_zbb"}; !slices.Equal(got, want) {
		t.Errorf("compile flags %q, want %q", got, want)
	}
	if got, want := riscvCross.linkFlags(), []string{"--target=riscv64-linux-gnu", "--sysroot=/cache/sysroot/riscv64-sysroot/root"}; !slices.Equal(got, want) {
		t.Errorf("link flags %q, want %q", got, want)
	}
	if none := (HostCross{}); none.set() || none.compileFlags() != nil || none.linkFlags() != nil {
		t.Error("the build machine's own host has target flags")
	}
}

// riscvOnX86: the riscv64 host built on an x86_64 build machine (xtask native: arches::build_machine's row and pointer_bits).
var riscvOnX86 = Config{Arch: "riscv64", PointerBits: 64, HostCross: riscvCross, BuildArch: "x86_64", BuildBits: 64}

// arm64 has no (linux_glibc, arm64) toolchain in Soong, as a riscv64 host has none (TestToolchainYasm): its host side takes the cross flags ahead of the common ones and no x86 toolchain flag.
// The build side is the build machine's linux_glibc toolchain without cross flags: what the x86_64 host side of a plain x86_64 build gets.
// Break: a host side that takes the x86 toolchain (-m64, -march=x86-64, --gcc-toolchain) or loses HostLink, or a build side with the cross target, fails here.
func TestHostCrossHostSide(t *testing.T) {
	arm64 := DeviceArch{Variant: "armv8-a"}
	plain := mustFlags(t, Config{Arch: "arm64", PointerBits: 64, ArchVariant: arm64.Variant}, arm64)
	cross := mustFlags(t, Config{Arch: "arm64", PointerBits: 64, ArchVariant: arm64.Variant, HostCross: riscvCross, BuildArch: "x86_64", BuildBits: 64}, arm64)
	x86 := mustFlags(t, Config{Arch: "x86_64", PointerBits: 64}, DeviceArch{})
	if cross.NoToolchain[Build] != "" || !slices.Equal(cross.Head[Build], x86.Head[Host]) || !slices.Equal(cross.Tail[Build], x86.Tail[Host]) || !slices.Equal(cross.Cpp[Build], x86.Cpp[Host]) {
		t.Errorf("build head %q tail %q, want the x86_64 host side's %q %q", cross.Head[Build], cross.Tail[Build], x86.Head[Host], x86.Tail[Host])
	}
	if _, ok := plain.Head[Build]; ok {
		t.Error("a plain build has a build side")
	}
	if plain.NoToolchain[Host] == "" || cross.NoToolchain[Host] == "" {
		t.Fatalf("arm64 host has a Soong toolchain: %q", plain.NoToolchain[Host])
	}
	if want := slices.Concat(riscvCross.compileFlags(), plain.Head[Host]); !slices.Equal(cross.Head[Host], want) {
		t.Errorf("host head %q, want %q", cross.Head[Host], want)
	}
	for _, f := range cross.Head[Host] {
		if f == "-m64" || strings.HasPrefix(f, "-march=x86") || strings.Contains(f, "gcc-toolchain") {
			t.Errorf("x86 flag %q on the cross host", f)
		}
	}
	for _, s := range []Side{Device, Host} {
		if !slices.Equal(cross.Link[s], riscvCross.linkFlags()) || plain.Link[s] != nil {
			t.Errorf("%v link %q, plain %q", s, cross.Link[s], plain.Link[s])
		}
	}
	if cross.Link[Build] != nil {
		t.Errorf("build link %q", cross.Link[Build])
	}
}

// The device source set on a cross host: Soong's device toolchain flags for the host arch, led by the host row's target, with the toolchain's -march dropped into Skipped -- the row's isa is the one ISA authority (riscv64_device.go's rv64gcv_zba_zbb_zbs would put V in every object).
// Break: a device side without the cross target, or keeping the toolchain's -march, fails here.
func TestHostCrossDeviceSide(t *testing.T) {
	plain := mustFlags(t, Config{Arch: "riscv64", PointerBits: 64}, DeviceArch{})
	cross := mustFlags(t, riscvOnX86, DeviceArch{})
	var dropped []string
	rest := slices.DeleteFunc(slices.Clone(plain.Head[Device]), func(f string) bool {
		d := strings.HasPrefix(f, "-march=") || strings.HasPrefix(f, "-mcpu=")
		if d {
			dropped = append(dropped, f)
		}
		return d
	})
	if len(dropped) == 0 {
		t.Fatalf("riscv64 device toolchain gives no -march: %q", plain.Head[Device])
	}
	if want := slices.Concat(riscvCross.compileFlags(), rest); !slices.Equal(cross.Head[Device], want) {
		t.Errorf("device head %q, want %q", cross.Head[Device], want)
	}
	for _, f := range dropped {
		if !slices.Contains(cross.Skipped, f) {
			t.Errorf("%q not in Skipped %q", f, cross.Skipped)
		}
	}
}

// A cross host's device side applies target.android_<arch> whatever the host row's isa: the ISA is a per-file question (isatier.go), not a per-block one. zlib's RVV defines reach libz on any cross host; only the tier file takes an extension.
// Break: a rule dropping the block when the isa lacks the ABI's extensions (the S2 baseline) fails here.
func TestCrossOSArchBlockApplies(t *testing.T) {
	g := graphFor(t, map[string]string{"p/Android.bp": `cc_library { name: "z", cflags: ["-DBASE"],
  arch: { riscv64: { cflags: ["-DARCH"] } },
  target: { linux_riscv64: { cflags: ["-DLINUX"] }, bionic_riscv64: { cflags: ["-DBIONIC"] }, android_riscv64: { cflags: ["-DRVV"] } } }`})
	g.cfg = riscvOnX86
	if got, want := g.flatten(g.lookup("z", Device), Device, Static).strs("cflags"), []string{"-DBASE", "-DARCH", "-DLINUX", "-DBIONIC", "-DRVV"}; !slices.Equal(got, want) {
		t.Errorf("cross device side: cflags %q, want %q", got, want)
	}
}

// A cross host builds the variant the build machine's own host builds: the variant is per goal, never per machine.
func TestCrossGoalSide(t *testing.T) {
	g := graphFor(t, map[string]string{"p/Android.bp": `cc_binary_host { name: "tool" }
cc_library { name: "lib" }
cc_library { name: "optout", device_supported: false }`})
	if got := g.ccGoalSide("lib"); got != Device {
		t.Fatalf("build machine's host: side %v, want device", got)
	}
	g.cfg.HostCross = riscvCross
	for goal, want := range map[string]Side{"tool": Host, "lib": Device, "optout": Host} {
		if got := g.ccGoalSide(goal); got != want {
			t.Errorf("%s: side %v, want %v", goal, got, want)
		}
	}
}

// The tool rule (Soong's BuildOSTarget for a tools dependency): a genrule's tool, its link closure and a generator tool are build-side nodes on a cross host, the consumer and its own libraries stay host-side; on the build machine's own host they are one host node.
// Break: a tool edge left on Host puts an ATL-host binary where the build executes it (Exec format error); checkMachines then fails, which the hand-made crossing edge at the end shows.
func TestCrossToolEdges(t *testing.T) {
	files := map[string]string{"p/Android.bp": `
cc_binary_host { name: "tool", srcs: ["tool.cc"], static_libs: ["libt"] }
cc_library_host_static { name: "libt", srcs: ["t.cc"] }
genrule { name: "gen", tools: ["tool"], cmd: "$(location tool) > $(out)", out: ["g.h"] }
cc_library { name: "lib", srcs: ["a.cc"], generated_headers: ["gen"], static_libs: ["libu"], host_supported: true }
cc_library_static { name: "libu", srcs: ["u.cc"], host_supported: true }
`, "p/tool.cc": "", "p/t.cc": "", "p/a.cc": "", "p/u.cc": ""}
	for _, c := range []struct {
		name       string
		cfg        Config
		tool, prod Side
	}{
		{"x86_64 on x86_64", Config{Arch: "x86_64", PointerBits: 64}, Host, Host},
		{"riscv64 on x86_64", riscvOnX86, Build, Host},
	} {
		g := graphForCfg(t, c.cfg, files)
		lib := g.node("lib", Host, Shared, "test")
		if lib == nil {
			t.Fatalf("%s: lib not built: %v", c.name, g.problems)
		}
		gen := g.nodes[key{"gen", c.prod, Gen}]
		if gen == nil || len(gen.rule.tools) != 1 {
			t.Fatalf("%s: genrule gen on %v with tools %v", c.name, c.prod, gen)
		}
		tool := gen.rule.tools[0]
		if tool.side != c.tool || len(tool.deps.static) != 1 || tool.deps.static[0].side != c.tool {
			t.Errorf("%s: tool on %v (static %v), want %v", c.name, tool.side, tool.deps.static, c.tool)
		}
		if lib.deps.static[0].side != c.prod {
			t.Errorf("%s: libu on %v, want %v", c.name, lib.deps.static[0].side, c.prod)
		}
		if gt := g.buildTool("tool", lib); gt != tool {
			t.Errorf("%s: generator tool %v is not the genrule's %v", c.name, gt, tool)
		}
		if err := g.checkMachines(); err != nil {
			t.Errorf("%s: %v", c.name, err)
		}
		if c.tool == Build {
			tool.deps.static = append(tool.deps.static, lib.deps.static[0])
			if err := g.checkMachines(); err == nil || !strings.Contains(err.Error(), "build/tool -> host/libu (link): on the host machine, want build") {
				t.Errorf("%s: a build tool linking a host library: %v", c.name, err)
			}
		}
	}
}

// device_first_generated_headers (Soong cc.go: the first device target's variant): a host tool waits on the device-side genrule and sees its header dir, as with generated_headers.
// Break: the property ignored leaves the host node without the genrule (adb's fastdeploy.cpp: deployagent.inc not found).
func TestDeviceFirstGeneratedHeaders(t *testing.T) {
	g := graphForCfg(t, Config{Arch: "x86_64", PointerBits: 64}, map[string]string{"p/Android.bp": `
genrule { name: "gen", cmd: "echo > $(out)", out: ["g.inc"] }
cc_binary_host { name: "tool", srcs: ["tool.cc"], device_first_generated_headers: ["gen"] }
`, "p/tool.cc": ""})
	tool := g.node("tool", Host, Binary, "test")
	gen := g.nodes[key{"gen", Device, Gen}]
	if tool == nil || gen == nil {
		t.Fatalf("tool %v, device gen %v: %v", tool, gen, g.problems)
	}
	if !tool.usedGens[gen] || len(tool.genIncs) == 0 {
		t.Errorf("tool does not use the device genrule: used %v, incs %v", tool.usedGens, tool.genIncs)
	}
}

// A provided module resolves per machine: a cross host's build tool links the build machine's copy (-build-provided), its products the host's (-provided); on the build machine both are the one -provided set.
func TestProvidedPerMachine(t *testing.T) {
	files := map[string]string{"p/Android.bp": `
cc_binary_host { name: "tool", srcs: ["tool.cc"], shared_libs: ["libprov"] }
genrule { name: "gen", tools: ["tool"], cmd: "$(location tool) > $(out)", out: ["g.h"] }
cc_library { name: "lib", srcs: ["a.cc"], generated_headers: ["gen"], shared_libs: ["libprov"], host_supported: true }
`, "p/tool.cc": "", "p/a.cc": ""}
	const hostLib, buildLib = "/host/libprov.so", "/build/libprov.so"
	for _, c := range []struct {
		name             string
		cfg              Config
		build            map[string]Provided
		toolLib, prodLib string
	}{
		{"x86_64 on x86_64", Config{Arch: "x86_64", PointerBits: 64}, nil, hostLib, hostLib},
		{"riscv64 on x86_64", riscvOnX86, map[string]Provided{"libprov": {Lib: buildLib}}, buildLib, hostLib},
	} {
		g := graphForCfg(t, c.cfg, files)
		g.provided = map[string]Provided{"libprov": {Lib: hostLib}}
		g.buildProvided = c.build
		lib := g.node("lib", Host, Shared, "test")
		if lib == nil {
			t.Fatalf("%s: lib not built: %v", c.name, g.problems)
		}
		tool := g.nodes[key{"gen", lib.side, Gen}].rule.tools[0]
		for _, n := range []struct {
			n    *Node
			want string
		}{{tool, c.toolLib}, {lib, c.prodLib}} {
			if len(n.n.deps.shared) != 1 || n.n.deps.shared[0].out != n.want || n.n.deps.shared[0].side != n.n.side {
				t.Errorf("%s: %s links %v, want %s on its own side", c.name, n.n.dir(), n.n.deps.shared, n.want)
			}
		}
		if err := g.checkMachines(); err != nil {
			t.Errorf("%s: %v", c.name, err)
		}
	}
}

// A cross host's own drivers (arches.toml cc / cxx) compile and link its device and host nodes; the build side keeps -cc / -cxx, so a tool the build executes is the build machine's.
// Its extra flags (cflags) ride every host-machine compile and link. On the build machine's own host nothing changes: no edge names a driver beyond the rule's.
// Break: ccTools returning the -cc pair for the host machine (the M63 link failure: libhwui linked by clang-19), or giving the build side the cross driver (an Exec format error tool), fails here.
func TestCrossDriversPerMachine(t *testing.T) {
	files := map[string]string{"p/Android.bp": `
cc_binary_host { name: "tool", srcs: ["tool.cc"] }
genrule { name: "gen", tools: ["tool"], cmd: "$(location tool) > $(out)", out: ["g.h"] }
cc_library { name: "lib", srcs: ["a.c", "b.cc"], generated_headers: ["gen"], host_supported: true }
`, "p/tool.cc": "", "p/a.c": "", "p/b.cc": ""}
	cross := riscvCross
	cross.CC, cross.CXX = "clang-21", "clang++-21"
	// module_flags rows for lib (a product module) and tool (built only on the build side): only lib's product edges take the flag
	cross.ModuleFlags = map[string][]string{"lib": {"-mno-relax"}, "tool": {"-mno-relax"}}
	tools := Tools{CC: "clang-19", CXX: "clang++-19", AR: "ar"}
	cfg := riscvOnX86
	cfg.HostCross = cross
	for s, want := range map[Side]string{Device: "clang++-21", Host: "clang++-21", Build: "clang++-19"} {
		if got := cfg.ccTools(s, tools).CXX; got != want {
			t.Errorf("%v: cxx %s, want %s", s, got, want)
		}
	}
	// an edge's lines up to the next build statement
	edge := func(ninja, prefix string) string {
		i := strings.Index(ninja, "build "+prefix)
		if i < 0 {
			t.Fatalf("no edge %s", prefix)
		}
		rest := ninja[i+1:]
		if j := strings.Index(rest, "\nbuild "); j >= 0 {
			rest = rest[:j]
		}
		return rest
	}
	g := graphForCfg(t, cfg, files)
	if g.node("lib", Host, Shared, "test") == nil {
		t.Fatalf("lib not built: %v", g.problems)
	}
	ninja := g.emit(tools)
	hostObj, buildObj := g.out+"/obj/host/lib/shared/p/", g.out+"/obj/build/tool/binary/p/"
	for prefix, want := range map[string]string{hostObj + "a.c.o": "cc = clang-21", hostObj + "b.cc.o": "cc = clang++-21", buildObj + "tool.cc.o": "cc = clang++-19"} {
		if e := edge(ninja, prefix); !strings.Contains(e, want) {
			t.Errorf("%s: want %q in %q", prefix, want, e)
		}
	}
	if e := edge(ninja, g.out+"/host/lib"); !strings.Contains(e, "cxx = clang++-21") {
		t.Errorf("host link without the cross driver: %q", e)
	}
	if e := edge(ninja, g.out+"/build/tool"); strings.Contains(e, "cxx =") {
		t.Errorf("build link names a driver: %q", e)
	}
	for prefix, want := range map[string]bool{hostObj + "a.c.o": true, hostObj + "b.cc.o": true, g.out + "/host/lib": true, buildObj + "tool.cc.o": false, g.out + "/build/tool": false} {
		if got := strings.Contains(edge(ninja, prefix), "-mno-relax"); got != want {
			t.Errorf("%s: module flag present %v, want %v", prefix, got, want)
		}
	}
	if err := g.checkModuleFlags(); err != nil {
		t.Errorf("rows naming tree modules: %v", err)
	}
	g.cfg.HostCross.ModuleFlags = map[string][]string{"absent": {"-mno-relax"}}
	if err := g.checkModuleFlags(); err == nil || !strings.Contains(err.Error(), "absent") {
		t.Errorf("a row naming no module: %v", err)
	}
	if got, err := parseModuleFlags("a=-x,a=-y,b=-z"); err != nil || !slices.Equal(got["a"], []string{"-x", "-y"}) || !slices.Equal(got["b"], []string{"-z"}) {
		t.Errorf("parseModuleFlags: %v %v", got, err)
	}
	if _, err := parseModuleFlags("a"); err == nil {
		t.Error("a pair without = accepted")
	}
	plain := graphForCfg(t, Config{Arch: "x86_64", PointerBits: 64}, files)
	plain.node("lib", Host, Shared, "test")
	if n := plain.emit(tools); strings.Contains(n, "  cxx = ") || strings.Contains(n, "clang-21") {
		t.Error("the build machine's own host names another driver")
	}
}

// A cross host's libc++ headers must lie under its sysroot: the distro's own include dir is the build machine's libc++. The sysroot prefix ends at a separator, so root-other is not under root.
func TestLibcxxInSysroot(t *testing.T) {
	for _, c := range []struct {
		dir   string
		cross HostCross
		ok    bool
	}{
		{"/usr/lib/llvm-19/include/c++/v1", riscvCross, false},
		{riscvCross.Sysroot + "/usr/include/c++/v1", riscvCross, true},
		{riscvCross.Sysroot + "-other/usr/include/c++/v1", riscvCross, false},
		{"/usr/lib/llvm-19/include/c++/v1", HostCross{}, true},
	} {
		if err := libcxxInSysroot(c.dir, c.cross); (err == nil) != c.ok {
			t.Errorf("%s under %q: err %v, want ok %v", c.dir, c.cross.Sysroot, err, c.ok)
		}
	}
}

// compat/ is read by device-side compiles only: a cross host's plan of host objects needs no compat/, so writeCompat (which wants the libc provider for api-level.h) is skipped.
// Break: a device object in the plan brings the libc requirement back -- writeCompat fails with "no provider for libc".
func TestCompatNeedsDeviceObjs(t *testing.T) {
	g := &Graph{order: []*Node{{key: key{name: "lib", side: Host, kind: Shared}, objs: []string{"lib.o"}}}}
	if g.hasDeviceObjs() {
		t.Fatal("host objects only: device objects reported")
	}
	g.order = append(g.order, &Node{key: key{name: "lib", side: Device, kind: Shared}, objs: []string{"lib-dev.o"}})
	if !g.hasDeviceObjs() {
		t.Fatal("device object not reported")
	}
	err := writeCompat(t.TempDir(), t.TempDir(), map[string]Provided{})
	if err == nil || !strings.Contains(err.Error(), "no provider for libc") {
		t.Errorf("writeCompat without a libc provider: %v", err)
	}
}
