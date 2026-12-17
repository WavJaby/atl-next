// SPDX-License-Identifier: AGPL-3.0-or-later

package main

import (
	"fmt"
	"path/filepath"
	"strings"
)

// PathMaps: the build-path prefixes (-path-map FROM=TO, in the order given, general first) every compile rewrites in the strings it embeds (__FILE__, assert and panic locations, debug info), so a shipped binary names no build machine path.
// clang -ffile-prefix-map and rustc --remap-path-prefix both take the last matching pair, so a specific pair goes after a general one.
// Soong needs none: it compiles from the tree root with relative paths and only maps /proc/self/cwd (cc/config/global.go); this build names absolute paths (-I, sources), so the prefixes are mapped instead.
type PathMaps []string

// Set parses one FROM=TO: both absolute, FROM without a trailing slash (a prefix of whole components).
func (m *PathMaps) Set(s string) error {
	from, to, ok := strings.Cut(s, "=")
	if !ok || !filepath.IsAbs(from) || !filepath.IsAbs(to) || strings.HasSuffix(from, "/") {
		return fmt.Errorf("%q is not FROM=TO with absolute paths and no trailing slash on FROM", s)
	}
	*m = append(*m, s)
	return nil
}

func (m *PathMaps) String() string { return strings.Join(*m, ",") }

func (m PathMaps) prefixed(flag string) []string {
	var out []string
	for _, p := range m {
		out = append(out, flag+p)
	}
	return out
}

// clang: the compiler flags of every C, C++ and assembler compile.
func (m PathMaps) clang() []string { return m.prefixed("-ffile-prefix-map=") }

// rust: the rustc flags of every Rust compile.
func (m PathMaps) rust() []string { return m.prefixed("--remap-path-prefix=") }
