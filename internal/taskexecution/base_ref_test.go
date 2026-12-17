package taskexecution

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/0xmarkhydra/codelocal/internal/repository"
)

// featureCheckout leaves the authoritative checkout on a feature branch with
// uncommitted work and returns the commit of the "stable" branch.
func featureCheckout(t *testing.T, repo repository.Checkout) string {
	t.Helper()
	base := strings.TrimSpace(gitTaskTest(t, repo.Root, "rev-parse", "HEAD"))
	gitTaskTest(t, repo.Root, "branch", "stable")
	gitTaskTest(t, repo.Root, "switch", "-qc", "feature/unrelated")
	if err := os.WriteFile(filepath.Join(repo.Root, "feature.txt"), []byte("feature\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gitTaskTest(t, repo.Root, "add", "feature.txt")
	gitTaskTest(t, repo.Root, "commit", "-qm", "feature")
	if err := os.WriteFile(filepath.Join(repo.Root, "wip.txt"), []byte("wip\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	return base
}

func ensureSafeTask(manager *Manager, repo repository.Checkout, taskID string) (Bundle, error) {
	return manager.EnsureLocal(context.Background(), PrepareRequest{
		TaskID: taskID, WorkspaceKey: "workspace", WorkspaceID: "ws", ProjectID: "project",
		Repositories: []repository.Checkout{repo},
	}, "agent", time.Minute)
}

func newBaseRefManager(t *testing.T) *Manager {
	return NewManager(NewStore(filepath.Join(t.TempDir(), "state")), NewLocalWorktreeProvider(filepath.Join(t.TempDir(), "worktrees")))
}

func TestTaskStartsFromConfiguredBaseRef(t *testing.T) {
	repo := makeTaskRepo(t)
	base := featureCheckout(t, repo)
	manager := newBaseRefManager(t)
	manager.SetBaseRef(" stable ")

	bundle, err := ensureSafeTask(manager, repo, "from-base")
	if err != nil {
		t.Fatal(err)
	}
	binding := bundle.RepositoryBindings[0]
	if binding.SourceRef != "stable" || binding.SourceRevision != base || binding.SourceDirty {
		t.Fatalf("unexpected provenance: %#v", binding)
	}
	if head := strings.TrimSpace(gitTaskTest(t, binding.LocalPath, "rev-parse", "HEAD")); head != base {
		t.Fatalf("task started at %s, want %s", head, base)
	}
	for _, name := range []string{"feature.txt", "wip.txt"} {
		if _, err := os.Stat(filepath.Join(binding.LocalPath, name)); !os.IsNotExist(err) {
			t.Fatalf("%s leaked from the authoritative checkout: %v", name, err)
		}
	}

	manager.SetBaseRef("")
	again, err := ensureSafeTask(manager, repo, "from-base")
	if err != nil || again.RepositoryBindings[0].SourceRef != "stable" {
		t.Fatalf("existing task changed base: %#v %v", again.RepositoryBindings, err)
	}
}

func TestTaskWithoutBaseRefKeepsCurrentCheckout(t *testing.T) {
	repo := makeTaskRepo(t)
	featureCheckout(t, repo)
	bundle, err := ensureSafeTask(newBaseRefManager(t), repo, "from-head")
	if err != nil {
		t.Fatal(err)
	}
	binding := bundle.RepositoryBindings[0]
	if binding.SourceRef != "" || !binding.SourceDirty {
		t.Fatalf("unexpected provenance: %#v", binding)
	}
	for _, name := range []string{"feature.txt", "wip.txt"} {
		if _, err := os.Stat(filepath.Join(binding.LocalPath, name)); err != nil {
			t.Fatal(err)
		}
	}
}

func TestTaskBaseRefFailsClosed(t *testing.T) {
	repo := makeTaskRepo(t)
	featureCheckout(t, repo)
	for _, ref := range []string{"origin/missing", "--all", "HEAD:app.txt"} {
		manager := newBaseRefManager(t)
		manager.SetBaseRef(ref)
		if _, err := ensureSafeTask(manager, repo, "bad-ref"); err == nil || !strings.Contains(err.Error(), RuntimeSettingTaskBaseRef) {
			t.Fatalf("ref %q: %v", ref, err)
		}
		if _, ok, err := manager.Store.Get("workspace", "bad-ref"); ok || err != nil {
			t.Fatalf("ref %q stored a bundle: %v %v", ref, ok, err)
		}
	}
}

func TestExistingTaskBranchIsNotRelabelledWithBaseRef(t *testing.T) {
	repo := makeTaskRepo(t)
	featureCheckout(t, repo)
	gitTaskTest(t, repo.Root, "branch", taskBranch("restored"))
	tip := strings.TrimSpace(gitTaskTest(t, repo.Root, "rev-parse", "HEAD"))
	manager := newBaseRefManager(t)
	manager.SetBaseRef("stable")
	bundle, err := ensureSafeTask(manager, repo, "restored")
	if err != nil {
		t.Fatal(err)
	}
	binding := bundle.RepositoryBindings[0]
	if binding.SourceRef != "" || binding.SourceRevision != tip {
		t.Fatalf("existing branch reported as based on stable: %#v", binding)
	}
}

func TestTaskKeepsItsBaseRefWhenExpanding(t *testing.T) {
	first, second := makeTaskRepo(t), makeTaskRepo(t)
	second.ID, second.RelativePath = "second", "second"
	featureCheckout(t, second)
	manager := newBaseRefManager(t)
	if _, err := ensureSafeTask(manager, first, "expanding"); err != nil {
		t.Fatal(err)
	}
	manager.SetBaseRef("origin/missing")
	bundle, err := ensureSafeTask(manager, second, "expanding")
	if err != nil {
		t.Fatal(err)
	}
	binding := bundle.RepositoryBindings[len(bundle.RepositoryBindings)-1]
	if bundle.BaseRef != "" || binding.SourceRef != "" || !binding.SourceDirty {
		t.Fatalf("existing task changed base: %#v", bundle)
	}
}
