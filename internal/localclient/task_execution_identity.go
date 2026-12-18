package localclient

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"github.com/0xmarkhydra/codelocal/internal/localfs"
	"github.com/0xmarkhydra/codelocal/internal/repository"
	"github.com/0xmarkhydra/codelocal/internal/taskexecution"
)

// nestedCheckout returns the directory below root, on the way to relative, that
// starts another Git checkout (linked worktree, nested clone or unregistered
// submodule). Links are resolved first.
func nestedCheckout(root, relative string) string {
	current := filepath.Join(root, filepath.FromSlash(relative))
	for {
		resolved, err := localfs.RealPath(current)
		if err == nil {
			current = resolved
			break
		}
		parent := filepath.Dir(current)
		if parent == current {
			return ""
		}
		current = parent
	}
	rootInfo, err := os.Stat(root)
	if err != nil {
		return ""
	}
	nested := ""
	for {
		if info, err := os.Stat(current); err == nil && os.SameFile(info, rootInfo) {
			return nested
		}
		if _, err := os.Lstat(filepath.Join(current, ".git")); err == nil {
			nested = current
		}
		parent := filepath.Dir(current)
		if parent == current {
			return ""
		}
		current = parent
	}
}

func rejectNestedCheckout(root, relative, workspacePath string) error {
	if nestedCheckout(root, relative) == "" {
		return nil
	}
	return fmt.Errorf("path %q belongs to a separate Git checkout that this task is not bound to; open that checkout as its own workspace", workspacePath)
}

// taskBindingFor distinguishes "repository not bound yet" from a stale bundle
// whose binding no longer matches the discovered repository.
func taskBindingFor(bundle taskexecution.Bundle, repo repository.Checkout) (taskexecution.RepositoryBinding, bool, error) {
	if binding, ok := taskBindingForRepository(bundle, repo); ok {
		return binding, true, nil
	}
	for _, binding := range bundle.RepositoryBindings {
		if binding.RepositoryPath == repo.RelativePath && taskexecution.SameRepository(repo.Root, binding) {
			return binding, true, nil
		}
		if binding.RepositoryID == repo.ID || binding.RepositoryPath == repo.RelativePath {
			return taskexecution.RepositoryBinding{}, false, taskexecution.ErrRepositoryCoverageChanged
		}
	}
	return taskexecution.RepositoryBinding{}, false, nil
}

type redactedError struct {
	message string
	err     error
}

func (r redactedError) Error() string { return r.message }
func (r redactedError) Unwrap() error { return r.err }

// redactTaskPaths hides the private worktree directory that filesystem and Git
// errors embed.
func (e *Engine) redactTaskPaths(err error) error {
	if err == nil || e.TaskExecutions == nil || e.TaskExecutions.Worktrees == nil {
		return err
	}
	base := e.TaskExecutions.Worktrees.BaseDir()
	variants := []string{base}
	if real, realErr := localfs.RealPath(base); realErr == nil {
		variants = append(variants, real)
	}
	message := err.Error()
	for _, path := range variants {
		for _, form := range []string{path, filepath.ToSlash(path)} {
			message = strings.ReplaceAll(message, form, "<task-worktrees>")
		}
	}
	if message == err.Error() {
		return err
	}
	return redactedError{message: message, err: err}
}

// boundRepository resolves and verifies one stored binding.
func (e *Engine) boundRepository(binding taskexecution.RepositoryBinding) (repository.Checkout, error) {
	for _, repo := range e.Repositories.All() {
		if repo.RelativePath != binding.RepositoryPath {
			continue
		}
		if repo.ID != binding.RepositoryID && !taskexecution.SameRepository(repo.Root, binding) {
			break
		}
		_, err := taskexecution.VerifyBinding(repo.Root, binding)
		return repo, err
	}
	return repository.Checkout{}, taskexecution.ErrRepositoryCoverageChanged
}

// effectiveTaskProvider is the provider an existing task is pinned to; the
// workspace preference only applies to tasks without a bundle.
func (e *Engine) effectiveTaskProvider(taskID string) (taskexecution.Provider, taskexecution.Bundle, bool, error) {
	bundle, ok, err := e.TaskExecutions.Store.Get(e.WorkspaceKey, taskID)
	if err != nil {
		return "", taskexecution.Bundle{}, false, err
	}
	if ok {
		return bundle.Provider, bundle, true, nil
	}
	return e.TaskExecutionProvider(), bundle, false, nil
}
