package main

import (
	"io/fs"

	"github.com/modemist/modemist/profiles"
)

func profilesFS() fs.FS { return profiles.FS }
