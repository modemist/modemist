// Package devui embeds a small developer console page used until the real
// web UI (PWA) exists. It talks to the same API.
package devui

import (
	"embed"
	"io/fs"
)

//go:embed index.html
var files embed.FS

// FS returns the page files with index.html at the root.
func FS() fs.FS { return files }
