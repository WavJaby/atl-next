// SPDX-License-Identifier: AGPL-3.0-or-later

package main

import (
	"encoding/json"
	"fmt"
	"path/filepath"
	"strings"
)

// Provided is a module providers.toml gives to providers outside the tree (`crate:`, `upstream:` and `system:`), built or resolved by xtask before the converter runs: it replaces the tree's definition, and dependents link its artifacts and get its headers and defines, as from a module the converter built.
type Provided struct {
	// absolute path dependents link: a shared object (.so) or an archive (.a)
	Lib string `json:"lib"`
	// header dirs dependents get as -isystem: searched after every -I, so compat/device keeps precedence over bionic's headers; system headers, as bionic's are
	Include []string `json:"include"`
	// header dirs dependents get as -I (Soong export_include_dirs): the guest libc++ runtimes' headers, as prebuilts/clang's soong/clangprebuilts.go exports them, ahead of bionic's -isystem
	ExportInclude []string `json:"export_include,omitempty"`
	Defines       []string `json:"defines"` // NAME=VALUE its headers depend on, given to dependents as -D (BoringSSL's symbol prefix)
	// set on a Rust module whose crate source a provider supplies (upstream BoringSSL's bssl-sys / bssl-crypto); Lib is then empty: the tree module is built (its crate name, features, crate and cc deps), compiling this source instead of its srcs
	Crate *ProvidedCrate `json:"crate,omitempty"`
}

// ProvidedCrate: what a provided Rust module compiles in place of its tree srcs.
type ProvidedCrate struct {
	Root    string   `json:"root"`    // absolute crate root
	Edition string   `json:"edition"` // the crate's own (its Cargo.toml), not the tree module's
	Cfgs    []string `json:"cfgs"`
	Env     []string `json:"env"` // NAME=VALUE in rustc's environment (bssl-sys BINDGEN_RS_FILE)
}

// providedCrate: the provided crate source of Rust node n's module on its side, nil for a tree crate.
func (g *Graph) providedCrate(n *Node) *ProvidedCrate {
	if !n.side.glibc() {
		return nil
	}
	return g.providedOn(n.side)[n.mod.Name].Crate
}

// Partial is a providers.toml row with `srcs`: the module is built from the tree without those sources, and links the provider's artifact (nil for `none`) for the symbols they defined: an archive (a crate's) whole, so the module defines them; a shared library first.
type Partial struct {
	Srcs     []string  `json:"srcs"` // relative to the module's directory, as its Android.bp writes them
	Provider *Provided `json:"provider"`
}

// parseDefines: -defines, comma-separated `module:MACRO` (MACRO = NAME or NAME=VALUE): providers.toml `defines` rows, the macros a module's device cc compiles get as -D after the device defines, or a device Rust crate's cfgs (rustDefineCfg).
// Each switches behaviour a patch to that module's source keys on it (xtask checks a patch reads it); the module is otherwise built as its Android.bp says.
func parseDefines(list string) (map[string][]string, error) {
	out := map[string][]string{}
	for _, pair := range strings.Split(list, ",") {
		if pair == "" {
			continue
		}
		m, d, ok := strings.Cut(pair, ":")
		if !ok || m == "" || d == "" || strings.HasPrefix(d, "=") {
			return nil, fmt.Errorf("%q is not module:MACRO", pair)
		}
		out[m] = append(out[m], d)
	}
	return out, nil
}

// rustDefineCfg: a `defines` entry as the cfg a device Rust crate gets: NAME -> `NAME`, NAME=VALUE -> `NAME="VALUE"` (the form Soong passes `cfgs` in, compiler.go cfgFlags).
func rustDefineCfg(d string) string {
	if name, value, ok := strings.Cut(d, "="); ok {
		return name + `="` + value + `"`
	}
	return d
}

// checkDefines: every `defines` row names a cc or Rust module with a device variant (a header-only or host-only module never compiles with them: the field would be silently dead). cc compiles get -D, Rust crates --cfg (rust.go).
// A name may also carry modules that compile nothing of their own (libEGL's ndk_library stub beside its cc_library_shared): the row needs one module under it that compiles on the device side.
// A row naming no module at all is reported with the other providers.toml rows.
func (g *Graph) checkDefines() {
	for _, name := range sortedKeys(keysOf(g.defines)) {
		var why []string
		compiled := false
		for _, m := range g.mods[Device][name] {
			t := g.baseType(m.Type)
			k, ok := kindOf(t, Shared)
			switch {
			case !isRustType(t) && (!ok || k == Headers):
				why = append(why, fmt.Sprintf("a %s, which compiles no C/C++ or Rust", m.Type))
			case g.noDeviceVariant(m):
				why = append(why, fmt.Sprintf("a %s, which has no device variant", m.Type))
			default:
				compiled = true
			}
		}
		if !compiled && len(why) > 0 {
			g.problem("providers.toml: %s: defines on %s", name, strings.Join(why, "; "))
		}
	}
}

// checkLibs: every provided entry names its artifact.
func checkLibs(provided map[string]Provided, partial map[string]Partial) error {
	for m, p := range provided {
		if p.Crate != nil {
			if p.Lib != "" || p.Crate.Root == "" {
				return fmt.Errorf("%s: a crate entry has a root and no lib", m)
			}
			continue
		}
		if p.Lib == "" {
			return fmt.Errorf("%s: no lib", m)
		}
	}
	for m, p := range partial {
		if p.Provider != nil && p.Provider.Lib == "" {
			return fmt.Errorf("%s: srcs provider without lib", m)
		}
	}
	return nil
}

// readJSON reads a file xtask native writes (-provided, -srcs); an empty path = none given.
func readJSON[T any](path string) (map[string]T, error) {
	if path == "" {
		return nil, nil
	}
	text, err := readFile(path)
	if err != nil {
		return nil, err
	}
	var out map[string]T
	return out, json.Unmarshal(text, &out)
}

// dropPartial removes the module's `srcs` row files from its sources and records each one found, for checkPartial.
func (g *Graph) dropPartial(n *Node, files []srcFile) []srcFile {
	// a bionic side builds the module whole: the rows replace sources glibc cannot build
	part, ok := g.partial[n.mod.Name]
	if !ok || !n.side.glibc() {
		return files
	}
	drop := map[string]bool{}
	for _, s := range part.Srcs {
		drop[filepath.Join(n.mod.Dir, s)] = true
	}
	var out []srcFile
	for _, f := range files {
		if f.gen == nil && drop[f.path] {
			g.droppedSrcs = addKey(g.droppedSrcs, n.mod.Name+"\x00"+f.path)
			continue
		}
		out = append(out, f)
	}
	return out
}

// partialProvider: the provided node a `srcs` row's provider links into n, nil for none. Named after its artifact: the module's own name is n's.
func (g *Graph) partialProvider(n *Node) *Node {
	part, ok := g.partial[n.mod.Name]
	if !ok || part.Provider == nil || !n.side.glibc() {
		return nil
	}
	lib := filepath.Base(part.Provider.Lib)
	return g.providedNode(strings.TrimSuffix(lib, filepath.Ext(lib)), n.side, *part.Provider)
}

// checkPartial: every file a `srcs` row lists must be a source of its module at the pin, a typo or a file upstream moved would otherwise drop nothing, silently.
// Checked per variant (sides and target blocks differ in sources: libandroid_runtime's Zygote JNI is target.android only, so the host variant a cross host builds lacks it):
// a file must be a source of some variant of the module; every built node whose variant lists it must have dropped it. A module the goals do not build: the file must at least exist.
func (g *Graph) checkPartial() error {
	var bad []string
	for _, name := range sortedKeys(keysOf(g.partial)) {
		var built []*Node
		for k, n := range g.nodes {
			if k.name == name && !n.provided {
				built = append(built, n)
			}
		}
		mods := append(append([]*Module{}, g.mods[Device][name]...), g.mods[Host][name]...)
		if len(mods) == 0 {
			continue // "names no module in the tree", reported with the other rows
		}
		for _, s := range g.partial[name].Srcs {
			path := filepath.Join(mods[0].Dir, s)
			listed := false
			for _, n := range built {
				if listsSrc(n.props, s) {
					listed = true
					if n.side.glibc() && !g.droppedSrcs[name+"\x00"+path] {
						bad = append(bad, fmt.Sprintf("%s: %s is a source of its %s variant but was not dropped", name, s, n.side))
					}
				}
			}
			for _, side := range []Side{Device, Host} {
				for _, m := range g.mods[side][name] {
					listed = listed || listsSrc(g.flatten(m, side, Shared), s)
				}
			}
			if len(built) > 0 && !listed {
				bad = append(bad, fmt.Sprintf("%s: %s is not one of its sources", name, s))
			} else if _, err := statPath(g.abs(path)); len(built) == 0 && err != nil {
				bad = append(bad, fmt.Sprintf("%s: %s does not exist", name, path))
			}
		}
	}
	if len(bad) > 0 {
		return fmt.Errorf("providers.toml srcs: %s", strings.Join(bad, "; "))
	}
	return nil
}

// listsSrc: props' `srcs` names file s (relative to the module dir), literally or by a glob.
func listsSrc(props *Obj, s string) bool {
	for _, e := range props.strs("srcs") {
		if ok, _ := filepath.Match(e, s); ok || e == s {
			return true
		}
	}
	return false
}

func keysOf[T any](m map[string]T) map[string]bool {
	out := map[string]bool{}
	for k := range m {
		out[k] = true
	}
	return out
}

// providedNode: the node of a provided module, one per side; no sources, so it is not in g.order.
// Its only edges: the tree module's export_header_lib_headers, which still reach its dependents -- header-only tree modules the provider's headers include as the replaced ones did (async_safe/log.h -> liblog_headers' android/log.h).
func (g *Graph) providedNode(name string, side Side, p Provided) *Node {
	kind := Shared
	if strings.HasSuffix(p.Lib, ".a") {
		kind = Static
	}
	k := key{name, side, kind}
	if n, ok := g.nodes[k]; ok {
		return n
	}
	n := &Node{key: k, mod: &Module{Name: name}, props: newObj(), out: p.Lib, provided: true}
	g.nodes[k] = n
	for _, dir := range p.ExportInclude {
		n.exports = append(n.exports, "-I"+dir)
	}
	for _, dir := range p.Include {
		n.exports = append(n.exports, "-isystem", dir)
	}
	for _, d := range p.Defines {
		n.exports = append(n.exports, "-D"+d)
	}
	if m := g.lookup(name, side); m != nil {
		for _, r := range g.flatten(m, side, kind).strs("export_header_lib_headers") {
			// a header dependency, so the dependents' compiles wait for what it generates
			if h := g.node(r, side, Headers, name); h != nil {
				n.deps.headers = append(n.deps.headers, h)
				n.exports = append(n.exports, h.exports...)
			}
		}
		n.exports = dedup(n.exports)
	}
	return n
}
