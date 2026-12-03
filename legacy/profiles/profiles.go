// Package profiles holds the module profile files compiled into Modemist.
// See README.md in this directory for the format.
package profiles

import "embed"

// FS contains */*.yaml (profiles and their *.test.yaml cases).
//
//go:embed */*.yaml
var FS embed.FS
