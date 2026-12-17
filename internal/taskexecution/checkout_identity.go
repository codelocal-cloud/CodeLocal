package taskexecution

import (
	"context"
	"os"
	"path/filepath"
	"strings"

	"github.com/0xmarkhydra/codelocal/internal/repository"
)

// Checkout is the filesystem identity of one Git checkout. It is read without
// spawning Git and never walks up to a parent repository.
type Checkout struct {
	GitDir    string
	CommonDir string
	Branch    string // empty when HEAD is detached
}

func gitPathFile(path, prefix string) (string, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return "", err
	}
	value, ok := strings.CutPrefix(strings.TrimSpace(string(raw)), prefix)
	if !ok || value == "" {
		return "", ErrBindingUnavailable
	}
	value = filepath.FromSlash(value)
	if !filepath.IsAbs(value) {
		value = filepath.Join(filepath.Dir(path), value)
	}
	return filepath.Clean(value), nil
}

func sameFile(a, b string) bool {
	left, leftErr := os.Stat(a)
	right, rightErr := os.Stat(b)
	return leftErr == nil && rightErr == nil && os.SameFile(left, right)
}

// InspectCheckout requires root itself to be the top of a Git checkout.
func InspectCheckout(root string) (Checkout, error) {
	dotGit := filepath.Join(root, ".git")
	info, err := os.Stat(dotGit)
	if err != nil {
		return Checkout{}, ErrBindingUnavailable
	}
	gitDir := dotGit
	if !info.IsDir() {
		if gitDir, err = gitPathFile(dotGit, "gitdir: "); err != nil {
			return Checkout{}, ErrBindingUnavailable
		}
	}
	commonDir := gitDir
	if linked, err := gitPathFile(filepath.Join(gitDir, "commondir"), ""); err == nil {
		commonDir = linked
		// A linked worktree's admin directory points back at its .git file. A
		// copied .git file would otherwise share another worktree's HEAD and index.
		back, err := gitPathFile(filepath.Join(gitDir, "gitdir"), "")
		if err != nil || !sameFile(back, dotGit) {
			return Checkout{}, ErrBindingUnavailable
		}
	}
	head, err := os.ReadFile(filepath.Join(gitDir, "HEAD"))
	if err != nil {
		return Checkout{}, ErrBindingUnavailable
	}
	branch, ok := strings.CutPrefix(strings.TrimSpace(string(head)), "ref: refs/heads/")
	if !ok {
		branch = ""
	}
	return Checkout{GitDir: gitDir, CommonDir: commonDir, Branch: branch}, nil
}

// VerifyBinding fails closed unless the bound directory is still a checkout of
// the same repository as sourceRoot. HEAD is deliberately not pinned: tasks
// commit, so callers report branch drift instead.
func VerifyBinding(sourceRoot string, binding RepositoryBinding) (Checkout, error) {
	bound, err := InspectCheckout(binding.LocalPath)
	if err != nil {
		return Checkout{}, err
	}
	source, err := InspectCheckout(sourceRoot)
	if err != nil || !sameFile(bound.CommonDir, source.CommonDir) {
		return Checkout{}, ErrBindingUnavailable
	}
	return bound, nil
}

// SameRepository reports whether a binding still belongs to the repository at
// sourceRoot even though its logical ID changed, for example after a remote was
// added: same Git directory and the commit it was bound at.
func SameRepository(sourceRoot string, binding RepositoryBinding) bool {
	if binding.SourceRevision == "" {
		return false
	}
	_, err := VerifyBinding(sourceRoot, binding)
	return err == nil && gitCommandOK(context.Background(), sourceRoot, "cat-file", "-e", binding.SourceRevision+"^{commit}")
}

func rekeyBindings(bindings []RepositoryBinding, requested []repository.Checkout) bool {
	changed := false
	for index, binding := range bindings {
		for _, repo := range requested {
			if binding.RepositoryPath == repo.RelativePath && binding.RepositoryID != repo.ID && SameRepository(repo.Root, binding) {
				bindings[index].RepositoryID = repo.ID
				changed = true
			}
		}
	}
	return changed
}
