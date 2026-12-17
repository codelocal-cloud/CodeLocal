package localfs

import (
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
)

const maxLinkDepth = 40

// RealPath is filepath.EvalSymlinks that also follows Windows junctions, which
// EvalSymlinks leaves in place and which could otherwise escape the root.
func RealPath(path string) (string, error) {
	resolved, err := filepath.EvalSymlinks(path)
	if err != nil || runtime.GOOS != "windows" {
		return resolved, err
	}
	for depth := 0; depth < maxLinkDepth; depth++ {
		next, changed := followFirstJunction(resolved)
		if !changed {
			return resolved, nil
		}
		if resolved, err = filepath.EvalSymlinks(next); err != nil {
			return "", err
		}
	}
	return "", errors.New("too many levels of links")
}

func followFirstJunction(path string) (string, bool) {
	separator := string(filepath.Separator)
	volume := filepath.VolumeName(path)
	parts := strings.Split(strings.TrimPrefix(path[len(volume):], separator), separator)
	current := volume + separator
	for index, part := range parts {
		current = filepath.Join(current, part)
		info, err := os.Lstat(current)
		if err != nil || info.Mode()&(os.ModeSymlink|os.ModeIrregular) == 0 {
			continue
		}
		// Other reparse points (cloud placeholders) are not links.
		target, err := os.Readlink(current)
		if err != nil {
			continue
		}
		if !filepath.IsAbs(target) {
			target = filepath.Join(filepath.Dir(current), target)
		}
		return filepath.Join(append([]string{target}, parts[index+1:]...)...), true
	}
	return path, false
}
