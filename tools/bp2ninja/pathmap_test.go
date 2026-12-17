// SPDX-License-Identifier: AGPL-3.0-or-later

package main

import (
	"slices"
	"testing"
)

func TestPathMapsParse(t *testing.T) {
	var m PathMaps
	for _, ok := range []string{"/home/u/atl-next=/atl", "/home/u/atl-next/wt/x=/atl/repo"} {
		if err := m.Set(ok); err != nil {
			t.Errorf("%q: %v", ok, err)
		}
	}
	for _, bad := range []string{"", "/a", "a=/b", "/a=b", "/a/=/b"} {
		if err := m.Set(bad); err == nil {
			t.Errorf("%q accepted", bad)
		}
	}
	if len(m) != 2 {
		t.Errorf("rejected values were kept: %q", m)
	}
}

// Order is the contract: both compilers let the last matching pair win, so the specific pair stays after the general one.
func TestPathMapFlags(t *testing.T) {
	m := PathMaps{"/h/atl-next=/atl", "/h/atl-next/wt/x=/atl/repo"}
	if got, want := m.clang(), []string{"-ffile-prefix-map=/h/atl-next=/atl", "-ffile-prefix-map=/h/atl-next/wt/x=/atl/repo"}; !slices.Equal(got, want) {
		t.Errorf("clang %q, want %q", got, want)
	}
	if got, want := m.rust(), []string{"--remap-path-prefix=/h/atl-next=/atl", "--remap-path-prefix=/h/atl-next/wt/x=/atl/repo"}; !slices.Equal(got, want) {
		t.Errorf("rust %q, want %q", got, want)
	}
	if PathMaps(nil).clang() != nil || PathMaps(nil).rust() != nil {
		t.Error("no maps, but flags")
	}
}

// Every side's global compile flags carry the maps last, after the cross host's target flags; a plan without maps is unchanged.
func TestPathMapsReachEverySide(t *testing.T) {
	maps := PathMaps{"/h/atl-next=/atl"}
	plain := mustFlags(t, Config{Arch: "x86_64", PointerBits: 64}, DeviceArch{})
	mapped := mustFlags(t, Config{Arch: "x86_64", PointerBits: 64, PathMaps: maps}, DeviceArch{})
	for _, s := range []Side{Device, Host} {
		if want := slices.Concat(plain.Head[s], maps.clang()); !slices.Equal(mapped.Head[s], want) {
			t.Errorf("%v head %q, want %q", s, mapped.Head[s], want)
		}
	}
}
