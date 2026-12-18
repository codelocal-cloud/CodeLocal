package taskexecution

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"

	"github.com/0xmarkhydra/codelocal/internal/repository"
	codelocalstate "github.com/0xmarkhydra/codelocal/internal/state"
)

// ErrDirtyRepository is retained for source compatibility with callers that
// referenced the old V1 behavior. V2 no longer rejects dirty authoritative
// checkouts; agents branch from committed HEAD and never copy dirty user state
// into their isolated worktree implicitly.
var ErrDirtyRepository = errors.New("repository has uncommitted changes")

type PrepareRequest struct {
	TaskID       string
	ProjectID    string
	WorkspaceID  string
	WorkspaceKey string
	Repositories []repository.Checkout
	BaseRef      string // Safe mode only; empty starts from the current checkout
}

type LocalWorktreeProvider struct{ baseDir string }

type createdWorktree struct {
	repo repository.Checkout
	path string
}

type sourceCheckoutState struct {
	head              string
	dirty             bool
	statusFingerprint string
}

func NewLocalWorktreeProvider(baseDir string) *LocalWorktreeProvider {
	baseDir = strings.TrimSpace(baseDir)
	if baseDir == "" {
		baseDir = filepath.Join(codelocalstate.Dir(), "worktrees")
	}
	return &LocalWorktreeProvider{baseDir: baseDir}
}

func gitCommandOutput(ctx context.Context, root string, args ...string) ([]byte, error) {
	cmd := exec.CommandContext(ctx, "git", append([]string{"-C", root}, args...)...)
	cmd.Env = append(os.Environ(), "PAGER=cat", "GIT_PAGER=cat", "CI=1")
	out, err := cmd.CombinedOutput()
	if err != nil {
		return out, fmt.Errorf("git %s: %w: %s", strings.Join(args, " "), err, strings.TrimSpace(string(out)))
	}
	return out, nil
}

func gitCommand(ctx context.Context, root string, args ...string) (string, error) {
	out, err := gitCommandOutput(ctx, root, args...)
	return strings.TrimSpace(string(out)), err
}

func gitCommandInput(ctx context.Context, root string, input []byte, args ...string) (string, error) {
	cmd := exec.CommandContext(ctx, "git", append([]string{"-C", root}, args...)...)
	cmd.Env = append(os.Environ(), "PAGER=cat", "GIT_PAGER=cat", "CI=1")
	cmd.Stdin = bytes.NewReader(input)
	out, err := cmd.CombinedOutput()
	if err != nil {
		return strings.TrimSpace(string(out)), fmt.Errorf("git %s: %w: %s", strings.Join(args, " "), err, strings.TrimSpace(string(out)))
	}
	return strings.TrimSpace(string(out)), nil
}

func gitCommandOK(ctx context.Context, root string, args ...string) bool {
	cmd := exec.CommandContext(ctx, "git", append([]string{"-C", root}, args...)...)
	cmd.Env = append(os.Environ(), "PAGER=cat", "GIT_PAGER=cat", "CI=1")
	return cmd.Run() == nil
}

func taskBranch(taskID string) string { return "codelocal/task/" + digestKey("branch", taskID)[:12] }

func validatePrepareRequest(req PrepareRequest) error {
	if strings.TrimSpace(req.TaskID) == "" || strings.TrimSpace(req.WorkspaceKey) == "" {
		return errors.New("taskId and workspaceKey are required")
	}
	if len(req.Repositories) == 0 {
		return errors.New("at least one repository is required")
	}
	return nil
}

func newBundle(req PrepareRequest) Bundle {
	return Bundle{SchemaVersion: 1, ID: "exec_" + digestKey(req.WorkspaceKey, req.TaskID), TaskID: req.TaskID,
		ProjectID: req.ProjectID, WorkspaceID: req.WorkspaceID, WorkspaceKey: req.WorkspaceKey,
		Provider: ProviderLocalWorktree, State: StatePreparing}
}

func (p *LocalWorktreeProvider) worktreePath(workspaceKey, taskID string, repo repository.Checkout) string {
	return filepath.Join(p.baseDir, digestKey("workspace", workspaceKey), digestKey("task", taskID),
		digestKey("repository", repo.ID, repo.RelativePath))
}

func sourceState(ctx context.Context, repo repository.Checkout) (sourceCheckoutState, error) {
	head, err := gitCommand(ctx, repo.Root, "rev-parse", "HEAD")
	if err != nil {
		return sourceCheckoutState{}, err
	}
	status, err := gitCommand(ctx, repo.Root, "status", "--porcelain=v1", "--untracked-files=all")
	if err != nil {
		return sourceCheckoutState{}, err
	}
	// The fingerprint is provenance/observability, not a merge authorization.
	// Reconciliation still uses per-file expected hashes/base revisions so an
	// untracked or subsequently changed user file can never be overwritten just
	// because this status fingerprint happened to match.
	diff, err := gitCommand(ctx, repo.Root, "diff", "--binary", "HEAD")
	if err != nil {
		return sourceCheckoutState{}, err
	}
	sum := sha256.Sum256([]byte(status + "\x00" + diff))
	return sourceCheckoutState{
		head:              strings.TrimSpace(head),
		dirty:             strings.TrimSpace(status) != "",
		statusFingerprint: hex.EncodeToString(sum[:]),
	}, nil
}

func safeSnapshotPath(root, relative string) (string, error) {
	relative = filepath.Clean(relative)
	if relative == "." || relative == "" || filepath.IsAbs(relative) || relative == ".." || strings.HasPrefix(relative, ".."+string(filepath.Separator)) {
		return "", fmt.Errorf("unsafe source snapshot path: %q", relative)
	}
	return filepath.Join(root, relative), nil
}

func copyUntrackedSourceFile(sourceRoot, targetRoot, relative string) error {
	source, err := safeSnapshotPath(sourceRoot, relative)
	if err != nil {
		return err
	}
	target, err := safeSnapshotPath(targetRoot, relative)
	if err != nil {
		return err
	}
	info, err := os.Lstat(source)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
		return err
	}
	if info.Mode()&os.ModeSymlink != 0 {
		link, err := os.Readlink(source)
		if err != nil {
			return err
		}
		return os.Symlink(link, target)
	}
	if !info.Mode().IsRegular() {
		return fmt.Errorf("unsupported untracked source file type: %s", relative)
	}
	data, err := os.ReadFile(source)
	if err != nil {
		return err
	}
	return os.WriteFile(target, data, info.Mode().Perm())
}

func snapshotSourceChanges(ctx context.Context, repo repository.Checkout, targetRoot string) error {
	patch, err := gitCommandOutput(ctx, repo.Root, "diff", "--binary", "--no-ext-diff", "HEAD", "--")
	if err != nil {
		return err
	}
	if len(bytes.TrimSpace(patch)) > 0 {
		if _, err := gitCommandInput(ctx, targetRoot, patch, "apply", "--binary", "--whitespace=nowarn", "-"); err != nil {
			return fmt.Errorf("snapshot tracked source changes: %w", err)
		}
	}
	untracked, err := gitCommandOutput(ctx, repo.Root, "ls-files", "--others", "--exclude-standard", "-z")
	if err != nil {
		return err
	}
	for _, item := range bytes.Split(untracked, []byte{0}) {
		// Git lists a nested repository or worktree as "dir/": it is another
		// checkout, not part of this repository's source.
		if len(item) == 0 || bytes.HasSuffix(item, []byte{'/'}) {
			continue
		}
		if err := copyUntrackedSourceFile(repo.Root, targetRoot, string(item)); err != nil {
			return fmt.Errorf("snapshot untracked source file %q: %w", string(item), err)
		}
	}
	return nil
}

// BaseDir is the private directory holding task worktrees.
func (p *LocalWorktreeProvider) BaseDir() string { return p.baseDir }

func validExistingWorktree(ctx context.Context, path string) (bool, error) {
	info, err := os.Stat(path)
	if os.IsNotExist(err) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	if !info.IsDir() || !gitCommandOK(ctx, path, "rev-parse", "--is-inside-work-tree") {
		return false, fmt.Errorf("existing task execution path is not a valid Git worktree: %s", path)
	}
	return true, nil
}

func worktreeAddArgs(ctx context.Context, repo repository.Checkout, path, branch, head string) []string {
	if gitCommandOK(ctx, repo.Root, "show-ref", "--verify", "--quiet", "refs/heads/"+branch) {
		return []string{"worktree", "add", path, branch}
	}
	return []string{"worktree", "add", "-b", branch, path, head}
}

func (p *LocalWorktreeProvider) ensureWorktree(ctx context.Context, req PrepareRequest, repo repository.Checkout, branch, head string) (string, bool, error) {
	path := p.worktreePath(req.WorkspaceKey, req.TaskID, repo)
	if err := codelocalstate.EnsurePrivateDir(filepath.Dir(path)); err != nil {
		return "", false, err
	}
	if reused, err := validExistingWorktree(ctx, path); err != nil || reused {
		return path, false, err
	}
	if _, err := gitCommand(ctx, repo.Root, worktreeAddArgs(ctx, repo, path, branch, head)...); err != nil {
		return path, false, err
	}
	if err := snapshotSourceChanges(ctx, repo, path); err != nil {
		_, _ = gitCommand(context.Background(), repo.Root, "worktree", "remove", "--force", path)
		return path, false, err
	}
	return path, true, nil
}

// resolveBaseRef returns the commit a task worktree starts from, and the ref to
// record for it.
func resolveBaseRef(ctx context.Context, repo repository.Checkout, branch, baseRef string) (string, string, error) {
	ref, recorded := baseRef, baseRef
	if gitCommandOK(ctx, repo.Root, "show-ref", "--verify", "--quiet", "refs/heads/"+branch) {
		ref, recorded = "refs/heads/"+branch, ""
	}
	head, err := gitCommand(ctx, repo.Root, "rev-parse", "--verify", "--quiet", "--end-of-options", ref+"^{commit}")
	if err != nil {
		return "", "", fmt.Errorf("%s %q is not a commit in repository %q; fetch it or change the setting", RuntimeSettingTaskBaseRef, baseRef, repo.RelativePath)
	}
	return head, recorded, nil
}

// prepareFromBaseRef starts a task at req.BaseRef without the authoritative
// checkout's branch or uncommitted changes. An existing task branch wins and is
// reported by its own tip.
func (p *LocalWorktreeProvider) prepareFromBaseRef(ctx context.Context, req PrepareRequest, repo repository.Checkout, branch string) (RepositoryBinding, *createdWorktree, error) {
	head, baseRef, err := resolveBaseRef(ctx, repo, branch, req.BaseRef)
	if err != nil {
		return RepositoryBinding{}, nil, err
	}
	path := p.worktreePath(req.WorkspaceKey, req.TaskID, repo)
	if err := codelocalstate.EnsurePrivateDir(filepath.Dir(path)); err != nil {
		return RepositoryBinding{}, nil, err
	}
	reused, err := validExistingWorktree(ctx, path)
	if err != nil {
		return RepositoryBinding{}, nil, err
	}
	var created *createdWorktree
	if !reused {
		if _, err := gitCommand(ctx, repo.Root, worktreeAddArgs(ctx, repo, path, branch, head)...); err != nil {
			return RepositoryBinding{}, nil, err
		}
		created = &createdWorktree{repo: repo, path: path}
	}
	binding := repositoryBinding(req, repo, branch, sourceCheckoutState{head: head}, path)
	binding.SourceRef = baseRef
	return binding, created, nil
}

func repositoryBinding(req PrepareRequest, repo repository.Checkout, branch string, source sourceCheckoutState, path string) RepositoryBinding {
	return RepositoryBinding{
		RepositoryID: repo.ID, RepositoryPath: repo.RelativePath, SourceRevision: source.head,
		SourceDirty: source.dirty, SourceStatusFingerprint: source.statusFingerprint,
		BranchName: branch, BindingID: "binding_" + digestKey(req.TaskID, repo.ID, repo.RelativePath), LocalPath: path,
	}
}

func rollbackWorktrees(created []createdWorktree) {
	for i := len(created) - 1; i >= 0; i-- {
		_, _ = gitCommand(context.Background(), created[i].repo.Root, "worktree", "remove", "--force", created[i].path)
	}
}

func (p *LocalWorktreeProvider) prepareRepository(ctx context.Context, req PrepareRequest, repo repository.Checkout, branch string) (RepositoryBinding, *createdWorktree, error) {
	if req.BaseRef != "" {
		return p.prepareFromBaseRef(ctx, req, repo, branch)
	}
	source, err := sourceState(ctx, repo)
	if err != nil {
		return RepositoryBinding{}, nil, err
	}
	path, created, err := p.ensureWorktree(ctx, req, repo, branch, source.head)
	if err != nil {
		return RepositoryBinding{}, nil, err
	}
	binding := repositoryBinding(req, repo, branch, source, path)
	if created {
		return binding, &createdWorktree{repo: repo, path: path}, nil
	}
	return binding, nil, nil
}

func (p *LocalWorktreeProvider) Prepare(ctx context.Context, req PrepareRequest) (Bundle, error) {
	if err := validatePrepareRequest(req); err != nil {
		return Bundle{}, err
	}
	if err := codelocalstate.EnsurePrivateDir(p.baseDir); err != nil {
		return Bundle{}, err
	}
	return p.prepareRepositories(ctx, req)
}

func (p *LocalWorktreeProvider) prepareRepositories(ctx context.Context, req PrepareRequest) (Bundle, error) {
	bundle, branch, created := newBundle(req), taskBranch(req.TaskID), []createdWorktree{}
	for _, repo := range req.Repositories {
		binding, added, err := p.prepareRepository(ctx, req, repo, branch)
		if err != nil {
			rollbackWorktrees(created)
			return Bundle{}, err
		}
		bundle.RepositoryBindings = append(bundle.RepositoryBindings, binding)
		if added != nil {
			created = append(created, *added)
		}
	}
	bundle.State = StateReady
	return bundle, nil
}

func (p *LocalWorktreeProvider) CanCleanup(ctx context.Context, repo repository.Checkout, binding RepositoryBinding) (bool, string, error) {
	status, err := gitCommand(ctx, binding.LocalPath, "status", "--porcelain")
	if err != nil {
		return false, "", err
	}
	if strings.TrimSpace(status) != "" {
		return false, "worktree has uncommitted changes", nil
	}
	if binding.BranchName == "" {
		return false, "worktree branch is unknown", nil
	}
	if !gitCommandOK(ctx, repo.Root, "merge-base", "--is-ancestor", binding.BranchName, "HEAD") {
		return false, "task branch contains commits not merged into the authoritative checkout", nil
	}
	return true, "safe to remove", nil
}

func (p *LocalWorktreeProvider) Cleanup(ctx context.Context, repo repository.Checkout, binding RepositoryBinding) error {
	ok, reason, err := p.CanCleanup(ctx, repo, binding)
	if err != nil {
		return err
	}
	if !ok {
		return errors.New(reason)
	}
	if _, err := gitCommand(ctx, repo.Root, "worktree", "remove", binding.LocalPath); err != nil {
		return err
	}
	if binding.BranchName == "" {
		return nil
	}
	_, err = gitCommand(ctx, repo.Root, "branch", "-d", binding.BranchName)
	return err
}
