package main

import (
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"github.com/modemist/modemist/internal/modem"
	"github.com/modemist/modemist/internal/profile"
)

// loadProfiles returns the built-in profiles plus the user's directory
// (dir, or the default one when dir is empty) and makes USB lookups use them.
func loadProfiles(dir string) (*profile.Registry, string, error) {
	if dir == "" {
		d, err := profile.DefaultDir()
		if err != nil {
			return nil, "", err
		}
		dir = d
	}
	reg, err := profile.WithUserDir(dir)
	if err != nil {
		return nil, dir, err
	}
	modem.UseProfiles(reg)
	return reg, dir, nil
}

func cmdProfile(args []string) error {
	if len(args) == 0 {
		return exitError{2, "profile: use list, check FILE... or test FILE.test.yaml..."}
	}
	fs := flag.NewFlagSet("profile", flag.ExitOnError)
	dir := fs.String("dir", "", "user profile directory (default: <config dir>/Modemist/profiles)")
	fs.Parse(args[1:])
	switch args[0] {
	case "list":
		reg, d, err := loadProfiles(*dir)
		if err != nil {
			return err
		}
		fmt.Printf("user profiles: %s\n\n", d)
		for _, p := range reg.All() {
			if p.Abstract {
				continue
			}
			fmt.Printf("%-22s %-6s %-36s %s\n", p.ID, p.Kind, p.Name, p.File)
			if len(p.Match.USB) > 0 || p.Match.Model != "" {
				fmt.Printf("%22s usb %s  model /%s/\n", "", strings.Join(p.Match.USB, " "), p.Match.Model)
			}
			if names := p.FeatureNames(); len(names) > 0 {
				fmt.Printf("%22s %s\n", "", strings.Join(names, ", "))
			}
		}
		return nil
	case "check":
		return checkFiles(fs.Args(), *dir)
	case "test":
		return testFiles(fs.Args(), *dir)
	}
	return exitError{2, "profile: unknown subcommand " + args[0]}
}

// checkFiles loads the given files on top of the built-in and user
// profiles and reports any problem.
func checkFiles(files []string, dir string) error {
	if len(files) == 0 {
		return exitError{2, "profile check: give one or more .yaml files"}
	}
	var extra []*profile.Profile
	var errs []error
	for _, f := range files {
		data, err := os.ReadFile(f)
		if err != nil {
			errs = append(errs, err)
			continue
		}
		p, err := profile.Decode(data, f)
		if err != nil {
			errs = append(errs, err)
			continue
		}
		extra = append(extra, p)
	}
	if err := errors.Join(errs...); err != nil {
		return err
	}
	if _, _, err := loadProfiles(dir); err != nil {
		return fmt.Errorf("built-in / user profiles: %w", err)
	}
	if _, err := registryWith(dir, extra); err != nil {
		return err
	}
	for _, p := range extra {
		fmt.Printf("ok  %s (%s)\n", p.ID, p.File)
	}
	return nil
}

func registryWith(dir string, extra []*profile.Profile) (*profile.Registry, error) {
	if dir == "" {
		dir, _ = profile.DefaultDir()
	}
	builtin, err := profile.LoadFS(profilesFS(), ".")
	if err != nil {
		return nil, err
	}
	user, err := profile.LoadDir(dir)
	if err != nil {
		return nil, err
	}
	return profile.NewRegistry(builtin, user, extra)
}

// testFiles runs *.test.yaml files; the profile file next to each one (same
// name without .test) is loaded too, so a new profile can be tested before
// it is installed.
func testFiles(files []string, dir string) error {
	if len(files) == 0 {
		return exitError{2, "profile test: give one or more .test.yaml files"}
	}
	failed := 0
	for _, f := range files {
		var extra []*profile.Profile
		sibling := strings.TrimSuffix(f, ".test.yaml") + ".yaml"
		if data, err := os.ReadFile(sibling); err == nil {
			p, err := profile.Decode(data, sibling)
			if err != nil {
				return err
			}
			extra = append(extra, p)
		}
		reg, err := registryWith(dir, extra)
		if err != nil {
			return err
		}
		data, err := os.ReadFile(f)
		if err != nil {
			return err
		}
		id, results, err := reg.RunTestFile(data)
		if err != nil {
			return fmt.Errorf("%s: %w", f, err)
		}
		fmt.Printf("%s (%s)\n", filepath.Base(f), id)
		sort.SliceStable(results, func(i, j int) bool { return len(results[i].Problems) > len(results[j].Problems) })
		for _, r := range results {
			if len(r.Problems) == 0 {
				fmt.Printf("  ok    %s\n", r.Name)
				continue
			}
			failed++
			fmt.Printf("  FAIL  %s\n", r.Name)
			for _, pr := range r.Problems {
				fmt.Printf("        %s\n", pr)
			}
		}
	}
	if failed > 0 {
		return exitError{1, fmt.Sprintf("%d case(s) failed", failed)}
	}
	return nil
}
