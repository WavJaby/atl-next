// SPDX-License-Identifier: AGPL-3.0-or-later

package main

import (
	"path/filepath"
	"slices"
)

// Goal atl-compat-config: the compat change lists of the code ATL runs, `<out>/gen/compatconfig/<module>.xml`, one per platform_compat_config module (java/platform_compat_config.go: process-compat-config
// --device-config over the src jar's *_compat_config.xml, which the ChangeId annotation processor wrote), as a device has them in etc/compatconfig of /system and of each APEX. PlatformCompat's input.
//   - Built: the modules whose src is on the boot classpath: a boot jar, a static lib of one (framework-wifi-pre-jarjar), or a direct `libs` entry of one (core-all, which core-oj and core-libart are carved from:
//     what a boot jar links is on the classpath at run time). The others (services, SystemUI, TeleService, Bluetooth's apps, ravenwood) describe code no ATL process loads.
//   - The merged file with metadata (--merged-config) is a build-side report: not written.

const (
	compatConfigGoal = "atl-compat-config"
	compatConfigGen  = "gen/compatconfig"
	compatConfigTool = "process-compat-config"
	compatConfigType = "platform_compat_config"
)

func (g *Graph) compatConfig() error {
	tm := g.lookup(compatConfigTool, g.cfg.toolSide())
	if tm == nil {
		g.notFound(compatConfigTool)
		g.problem("goal %s: host tool %s not found", compatConfigGoal, compatConfigTool)
		return nil
	}
	script, why := pythonTool(g, tm)
	if why != "" {
		g.problem("goal %s: %s is a python_binary_host %s (unsupported)", compatConfigGoal, compatConfigTool, why)
		return nil
	}
	jars, err := g.bootJars()
	if err != nil {
		return err
	}
	onBoot := map[string]bool{}
	var statics func(n *jNode)
	statics = func(n *jNode) {
		if onBoot[n.name] {
			return
		}
		onBoot[n.name] = true
		for _, s := range n.statics {
			statics(s)
		}
	}
	for _, b := range jars {
		n := g.bootJarNode(b, compatConfigGoal)
		if n == nil {
			// a list written without this jar's changes would answer "enabled" for them
			g.problem("goal %s: boot jar %s has no Java node", compatConfigGoal, b)
			return nil
		}
		statics(n)
		for _, l := range n.props.strs("libs") {
			onBoot[l] = true
		}
	}
	var names []string
	for _, list := range g.mods[Device] {
		for _, m := range list {
			if m.Type == compatConfigType {
				names = append(names, m.Name)
			}
		}
	}
	slices.Sort(names)
	for _, name := range slices.Compact(names) {
		src, _ := splitTag(g.resolveDefaults(g.lookup(name, Device), Device, map[string]bool{}).str("src"))
		if len(src) < 2 || src[0] != ':' {
			g.problem("goal %s: %s: src %q is not a module reference", compatConfigGoal, name, src)
			continue
		}
		lib := src[1:]
		if m := g.lookupJava(lib, Device); m != nil && g.baseType(m.Type) == "java_sdk_library" {
			lib += ".impl"
		}
		if !onBoot[lib] {
			continue
		}
		n := g.jnode(lib, Device, name)
		if n == nil || n.implRes == "" {
			g.problem("goal %s: %s: %s has no jar", compatConfigGoal, name, lib)
			continue
		}
		out := filepath.Join(g.out, compatConfigGen, name+".xml")
		g.java.edge("compat_config", []string{out}, []string{n.implRes}, absAll(g, script), nil, [][2]string{{"script", esc(g.abs(script[0]))}})
		g.java.outs = append(g.java.outs, out)
	}
	return nil
}
