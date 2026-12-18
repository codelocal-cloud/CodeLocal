package localclient

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"

	"github.com/0xmarkhydra/codelocal/internal/taskexecution"
)

var taskProviders = []taskexecution.Provider{taskexecution.ProviderLocalWorktree, taskexecution.ProviderActiveCheckout}

func addMobileDir(t *testing.T, auth string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Join(auth, "mobile"), 0o755); err != nil {
		t.Fatal(err)
	}
	commitRepoFile(t, auth, "mobile/pubspec.yaml", "name: fixture\n")
}

func newSingleRepoEngine(t *testing.T) (*Engine, string) {
	t.Helper()
	root := makeNestedGitRepo(t, t.TempDir(), "solo", "a.txt")
	t.Setenv("CODELOCAL_STATE_DIR", filepath.Join(t.TempDir(), "state"))
	engine, err := New(root, "solo-test", "solo", "device::solo-test", "device")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(engine.Close)
	return engine, root
}

func runTaskCommand(t *testing.T, engine *Engine, taskID, owner, command, cwd string) (map[string]any, string) {
	t.Helper()
	args := taskExecutionArgs(taskID, owner)
	args["command"], args["cwd"], args["yieldMs"], args["timeoutMs"] = command, cwd, 10000, 30000
	result, err := engine.runCommand(context.Background(), args, HandleOptions{SessionID: owner})
	if err != nil {
		t.Fatal(err)
	}
	stdout, _ := result["stdout"].(map[string]any)
	return result, strings.TrimSpace(fmt.Sprint(stdout["text"]))
}

func TestTaskTerminalPreservesRepositorySubdirectory(t *testing.T) {
	for _, provider := range taskProviders {
		t.Run(string(provider), func(t *testing.T) {
			engine, _, auth := newMultiRepoEngine(t)
			engine.SetTaskExecutionProvider(provider)
			addMobileDir(t, auth)
			args := taskExecutionArgs("task-cwd-subdir", "session-a")
			opts := HandleOptions{SessionID: "session-a"}
			for _, prepare := range []bool{true, false} {
				target, cwd, err := engine.taskExecutionBindingForCWD(context.Background(), args, opts, "backend/auth/mobile", prepare)
				if err != nil {
					t.Fatal(err)
				}
				if !target.Active || target.Provider != provider || target.RepositoryPath != "mobile" {
					t.Fatalf("unexpected target: %#v", target)
				}
				want, err := target.FS.Existing("mobile")
				if err != nil {
					t.Fatal(err)
				}
				if cwd != want {
					t.Fatalf("prepare=%v: cwd=%q, want %q", prepare, cwd, want)
				}
			}
			for _, bad := range []string{"backend/auth/missing", "backend/auth/mobile/pubspec.yaml", "backend/auth/../../..", auth} {
				if _, _, err := engine.taskExecutionBindingForCWD(context.Background(), args, opts, bad, true); err == nil {
					t.Fatalf("invalid cwd %q silently accepted", bad)
				}
			}
			result, prefix := runTaskCommand(t, engine, "task-cwd-subdir", "session-a", "git rev-parse --show-prefix", "backend/auth/mobile")
			if prefix != "mobile/" {
				t.Fatalf("subprocess ran in the wrong directory: %q %#v", prefix, result)
			}
			metadata, _ := result["taskExecution"].(map[string]any)
			if metadata["provider"] != string(provider) || metadata["cwd"] != "backend/auth/mobile" || metadata["head"] == "" || metadata["branch"] == "" {
				t.Fatalf("polled snapshot lost task execution metadata: %#v", result)
			}
			polled, err := engine.Handle(context.Background(), "process_poll", map[string]any{"processId": result["processId"]}, opts)
			if err != nil {
				t.Fatal(err)
			}
			if _, ok := polled.(map[string]any)["taskExecution"]; !ok {
				t.Fatalf("process_poll lost metadata: %#v", polled)
			}
		})
	}
}

func TestTaskProviderStaysPinnedAcrossPreferenceSwitch(t *testing.T) {
	for index, pinned := range taskProviders {
		t.Run(string(pinned), func(t *testing.T) {
			engine, _, auth := newMultiRepoEngine(t)
			engine.SetTaskExecutionProvider(pinned)
			args := taskExecutionArgs("task-pinned", "session-a")
			opts := HandleOptions{SessionID: "session-a"}
			first, _, err := engine.taskExecutionBindingForCWD(context.Background(), args, opts, "backend/auth", true)
			if err != nil {
				t.Fatal(err)
			}
			engine.SetTaskExecutionProvider(taskProviders[1-index])
			want := first.FS.Root
			if pinned == taskexecution.ProviderActiveCheckout {
				want = engine.Root
			}
			target, cwd, err := engine.taskExecutionBindingForCWD(context.Background(), args, opts, ".", true)
			if err != nil {
				t.Fatal(err)
			}
			if target.Provider != pinned || cwd != want {
				t.Fatalf("root cwd changed provider: provider=%q cwd=%q want=%q (%s)", target.Provider, cwd, want, auth)
			}
			sub, subCWD, err := engine.taskExecutionBindingForCWD(context.Background(), args, opts, "backend/auth", true)
			if err != nil {
				t.Fatal(err)
			}
			if sub.Provider != pinned || subCWD != first.FS.Root {
				t.Fatalf("sub cwd changed provider: %#v %q", sub, subCWD)
			}
		})
	}
}

func TestTaskRejectsNestedLinkedWorktree(t *testing.T) {
	for _, provider := range taskProviders {
		t.Run(string(provider), func(t *testing.T) {
			engine, _, auth := newMultiRepoEngine(t)
			engine.SetTaskExecutionProvider(provider)
			gitTestRun(t, auth, "worktree", "add", "-q", "-b", "preview", filepath.Join(auth, ".worktrees", "preview"))
			args := taskExecutionArgs("task-nested", "session-a")
			opts := HandleOptions{SessionID: "session-a"}
			ctx := context.Background()
			nested := "backend/auth/.worktrees/preview"
			if _, err := engine.taskExactEdit(ctx, args, opts, "backend/auth/login.go", "initial\n", "changed\n", false, ""); err != nil {
				t.Fatalf("unignored nested worktree must not break task creation: %v", err)
			}
			attempts := map[string]func() error{
				"cwd": func() error {
					_, _, err := engine.taskExecutionBindingForCWD(ctx, args, opts, nested, true)
					return err
				},
				"read":  func() error { _, err := engine.taskReadFile(ctx, args, opts, nested+"/login.go", 0, 0); return err },
				"write": func() error { _, err := engine.taskWriteFile(ctx, args, opts, nested+"/new.go", "x\n", ""); return err },
				"diff": func() error {
					_, err := engine.taskGitTarget(ctx, args, opts, "", nested+"/login.go", false)
					return err
				},
				"verify": func() error {
					_, err := engine.taskVerifyChanges(ctx, args, opts, []string{nested + "/login.go"}, "")
					return err
				},
			}
			for name, attempt := range attempts {
				if err := attempt(); err == nil || !strings.Contains(err.Error(), "separate Git checkout") {
					t.Fatalf("%s: nested worktree was not rejected: %v", name, err)
				}
			}

			direct, err := New(filepath.Join(auth, ".worktrees", "preview"), "preview-test", "preview", "device::preview-test", "device")
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(direct.Close)
			direct.SetTaskExecutionProvider(provider)
			if _, err := direct.taskReadFile(ctx, taskExecutionArgs("task-preview", "session-b"), HandleOptions{SessionID: "session-b"}, "login.go", 0, 0); err != nil {
				t.Fatalf("worktree opened as its own workspace must work: %v", err)
			}
			if _, _, err := direct.taskExecutionBindingForCWD(ctx, taskExecutionArgs("task-preview", "session-b"), HandleOptions{SessionID: "session-b"}, ".", true); err != nil {
				t.Fatalf("worktree opened as its own workspace must run commands: %v", err)
			}
		})
	}
}

func TestLiveSingleRepoRootCWDRespectsLease(t *testing.T) {
	engine, root := newSingleRepoEngine(t)
	engine.SetTaskExecutionProvider(taskexecution.ProviderActiveCheckout)
	target, cwd, err := engine.taskExecutionBindingForCWD(context.Background(), taskExecutionArgs("live-a", "session-a"), HandleOptions{SessionID: "session-a"}, ".", true)
	if err != nil || cwd != engine.Root || !target.Active {
		t.Fatalf("live root routing: %q %#v %v (%s)", cwd, target, err, root)
	}
	if _, _, err := engine.taskExecutionBindingForCWD(context.Background(), taskExecutionArgs("live-b", "session-b"), HandleOptions{SessionID: "session-b"}, ".", true); err == nil {
		t.Fatal("second live task ran in a leased checkout")
	}
}

func TestTaskGitAndTerminalMutationsRespectLease(t *testing.T) {
	engine, _, _ := newMultiRepoEngine(t)
	ctx := context.Background()
	owner := taskExecutionArgs("task-lease", "session-a")
	if _, err := engine.taskExactEdit(ctx, owner, HandleOptions{SessionID: "session-a"}, "backend/auth/login.go", "initial\n", "a\n", false, ""); err != nil {
		t.Fatal(err)
	}
	intruder := taskExecutionArgs("task-lease", "session-b")
	opts := HandleOptions{SessionID: "session-b"}
	if _, err := engine.taskGitTarget(ctx, intruder, opts, "backend/auth", "", true); err == nil {
		t.Fatal("git mutation bypassed the lease")
	}
	if _, _, err := engine.taskExecutionBindingForCWD(ctx, intruder, opts, ".", true); err == nil {
		t.Fatal("root terminal bypassed the lease")
	}
}

func TestTaskStaleBindingFailsClosed(t *testing.T) {
	engine, _, _ := newMultiRepoEngine(t)
	ctx := context.Background()
	args := taskExecutionArgs("task-stale", "session-a")
	opts := HandleOptions{SessionID: "session-a"}
	target, _, err := engine.taskExecutionBindingForCWD(ctx, args, opts, "backend/auth", true)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(filepath.Join(target.Binding.LocalPath, ".git")); err != nil {
		t.Fatal(err)
	}
	gitTestRun(t, target.Binding.LocalPath, "init", "-q")
	for _, prepare := range []bool{false, true} {
		if _, _, err := engine.taskExecutionBindingForCWD(ctx, args, opts, "backend/auth", prepare); err == nil {
			t.Fatalf("prepare=%v: foreign repository accepted as task checkout", prepare)
		}
	}
	if _, err := engine.taskReadFile(ctx, args, opts, "backend/auth/login.go", 0, 0); err == nil {
		t.Fatal("read used a stale binding")
	}
	if _, err := engine.taskGitStatus(args); err == nil {
		t.Fatal("git status used a stale binding")
	}
}

func TestTaskBranchDriftIsReported(t *testing.T) {
	engine, _, _ := newMultiRepoEngine(t)
	ctx := context.Background()
	args := taskExecutionArgs("task-drift", "session-a")
	opts := HandleOptions{SessionID: "session-a"}
	target, _, err := engine.taskExecutionBindingForCWD(ctx, args, opts, "backend/auth", true)
	if err != nil {
		t.Fatal(err)
	}
	if taskExecutionMetadata(target)["branchDrift"] != false {
		t.Fatalf("fresh binding reported drift: %#v", taskExecutionMetadata(target))
	}
	gitTestRun(t, target.Binding.LocalPath, "switch", "-qc", "unexpected")
	target, _, err = engine.taskExecutionBindingForCWD(ctx, args, opts, "backend/auth", false)
	if err != nil {
		t.Fatal(err)
	}
	metadata := taskExecutionMetadata(target)
	if metadata["branchDrift"] != true || metadata["branch"] != "unexpected" {
		t.Fatalf("branch drift not reported: %#v", metadata)
	}
}

func TestTaskResumeAndParallelTasksKeepTheirOwnBindings(t *testing.T) {
	engine, _, auth := newMultiRepoEngine(t)
	ctx := context.Background()
	var wg sync.WaitGroup
	roots := make([]string, 2)
	errs := make([]error, 2)
	for index, name := range []string{"a", "b"} {
		wg.Add(1)
		go func() {
			defer wg.Done()
			args := taskExecutionArgs("task-"+name, "session-"+name)
			opts := HandleOptions{SessionID: "session-" + name}
			if _, errs[index] = engine.taskWriteFile(ctx, args, opts, "backend/auth/"+name+".txt", name, ""); errs[index] != nil {
				return
			}
			var target taskExecutionTarget
			target, _, errs[index] = engine.taskExecutionBindingForCWD(ctx, args, opts, "backend/auth", true)
			if errs[index] == nil {
				roots[index] = target.FS.Root
			}
		}()
	}
	wg.Wait()
	if errs[0] != nil || errs[1] != nil || roots[0] == roots[1] {
		t.Fatalf("parallel tasks shared or failed a binding: %v %v %v", roots, errs[0], errs[1])
	}
	for index, other := range []string{"b.txt", "a.txt"} {
		if _, err := os.Stat(filepath.Join(roots[index], other)); !os.IsNotExist(err) {
			t.Fatalf("task saw the other task's file %s: %v", other, err)
		}
		if _, err := os.Stat(filepath.Join(auth, other)); !os.IsNotExist(err) {
			t.Fatalf("authoritative checkout was modified: %v", err)
		}
	}
	resumed, err := New(engine.Root, engine.WorkspaceID, engine.WorkspaceName, engine.WorkspaceKey, engine.DeviceID)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(resumed.Close)
	target, _, err := resumed.taskExecutionBindingForCWD(ctx, taskExecutionArgs("task-a", "session-a"), HandleOptions{SessionID: "session-a"}, "backend/auth", false)
	if err != nil || !target.Active || target.FS.Root != roots[0] {
		t.Fatalf("resume lost the binding: %#v %v", target, err)
	}
}

func TestTaskCWDRejectsLinkEscape(t *testing.T) {
	for _, provider := range taskProviders {
		t.Run(string(provider), func(t *testing.T) {
			engine, _, _ := newMultiRepoEngine(t)
			engine.SetTaskExecutionProvider(provider)
			args := taskExecutionArgs("task-escape", "session-a")
			opts := HandleOptions{SessionID: "session-a"}
			target, _, err := engine.taskExecutionBindingForCWD(context.Background(), args, opts, "backend/auth", true)
			if err != nil {
				t.Fatal(err)
			}
			// Link inside the bound checkout, after it exists.
			outside := t.TempDir()
			link := filepath.Join(target.FS.Root, "escape")
			if runtime.GOOS == "windows" {
				if out, err := exec.Command("cmd", "/c", "mklink", "/J", link, outside).CombinedOutput(); err != nil {
					t.Skipf("junction unavailable: %v %s", err, out)
				}
			} else if err := os.Symlink(outside, link); err != nil {
				t.Skipf("symlink unavailable: %v", err)
			}
			_, cwd, err := engine.taskExecutionBindingForCWD(context.Background(), args, opts, "backend/auth/escape", true)
			if err == nil || !strings.Contains(err.Error(), "escapes") {
				t.Fatalf("link escape accepted: %q %v", cwd, err)
			}
		})
	}
}

func TestTaskErrorsDoNotLeakWorktreePath(t *testing.T) {
	engine, _, _ := newMultiRepoEngine(t)
	args := taskExecutionArgs("task-leak", "session-a")
	opts := HandleOptions{SessionID: "session-a"}
	target, _, err := engine.taskExecutionBindingForCWD(context.Background(), args, opts, "backend/auth", true)
	if err != nil {
		t.Fatal(err)
	}
	for tool, extra := range map[string]map[string]any{
		"run_command": {"command": "git status", "cwd": "backend/auth/missing"},
		"read_file":   {"path": "backend/auth/missing.go"},
	} {
		call := taskExecutionArgs("task-leak", "session-a")
		for key, value := range extra {
			call[key] = value
		}
		_, err := engine.Handle(context.Background(), tool, call, opts)
		if err == nil {
			t.Fatalf("%s: expected an error", tool)
		}
		for _, private := range []string{target.FS.Root, target.Binding.LocalPath, filepath.ToSlash(target.FS.Root)} {
			if strings.Contains(err.Error(), private) {
				t.Fatalf("%s leaked the worktree path: %v", tool, err)
			}
		}
	}
}

func TestTaskSurvivesRepositoryIdentityChange(t *testing.T) {
	for _, provider := range taskProviders {
		t.Run(string(provider), func(t *testing.T) {
			engine, _, auth := newMultiRepoEngine(t)
			engine.SetTaskExecutionProvider(provider)
			ctx := context.Background()
			args := taskExecutionArgs("task-remote", "session-a")
			opts := HandleOptions{SessionID: "session-a"}
			first, cwd, err := engine.taskExecutionBindingForCWD(ctx, args, opts, "backend/auth", true)
			if err != nil {
				t.Fatal(err)
			}
			gitTestRun(t, auth, "remote", "add", "origin", "https://example.invalid/team/auth.git")
			restarted, err := New(engine.Root, engine.WorkspaceID, engine.WorkspaceName, engine.WorkspaceKey, engine.DeviceID)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(restarted.Close)
			restarted.SetTaskExecutionProvider(provider)
			for _, prepare := range []bool{false, true, false} {
				target, again, err := restarted.taskExecutionBindingForCWD(ctx, args, opts, "backend/auth", prepare)
				if err != nil || !target.Active || again != cwd {
					t.Fatalf("prepare=%v: binding lost after identity change: %q %v (%s)", prepare, again, err, first.Repository.ID)
				}
			}
			if _, err := restarted.taskGitStatus(args); err != nil {
				t.Fatal(err)
			}
		})
	}
}

func TestLiveRootRepositoryLeaseWithNestedRepository(t *testing.T) {
	root := makeNestedGitRepo(t, t.TempDir(), "mono", "a.txt")
	makeNestedGitRepo(t, root, "lib", "b.txt")
	t.Setenv("CODELOCAL_STATE_DIR", filepath.Join(t.TempDir(), "state"))
	engine, err := New(root, "mono-test", "mono", "device::mono-test", "device")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(engine.Close)
	engine.SetTaskExecutionProvider(taskexecution.ProviderActiveCheckout)
	ctx := context.Background()
	if _, _, err := engine.taskExecutionBindingForCWD(ctx, taskExecutionArgs("mono-a", "session-a"), HandleOptions{SessionID: "session-a"}, ".", true); err != nil {
		t.Fatal(err)
	}
	if _, _, err := engine.taskExecutionBindingForCWD(ctx, taskExecutionArgs("mono-b", "session-b"), HandleOptions{SessionID: "session-b"}, ".", true); err == nil {
		t.Fatal("second live task ran in a leased root repository")
	}
}

func TestLiveCommandTakesNoLeaseBeforeApproval(t *testing.T) {
	engine, _ := newSingleRepoEngine(t)
	engine.SetTaskExecutionProvider(taskexecution.ProviderActiveCheckout)
	args := taskExecutionArgs("live-blocked", "session-a")
	args["command"], args["cwd"] = "git push --force origin main", "."
	result, err := engine.runCommand(context.Background(), args, HandleOptions{SessionID: "session-a"})
	if err != nil {
		t.Fatal(err)
	}
	if result["processId"] != nil {
		t.Fatalf("command unexpectedly ran: %#v", result)
	}
	if _, ok, err := engine.TaskExecutions.Store.Get(engine.WorkspaceKey, "live-blocked"); err != nil || ok {
		t.Fatalf("unapproved command claimed the live checkout: ok=%v err=%v", ok, err)
	}
}

func TestTaskCWDAcceptsWindowsSeparatorsAndCase(t *testing.T) {
	if runtime.GOOS != "windows" {
		t.Skip("Windows path semantics")
	}
	for _, provider := range taskProviders {
		t.Run(string(provider), func(t *testing.T) {
			engine, _, auth := newMultiRepoEngine(t)
			engine.SetTaskExecutionProvider(provider)
			addMobileDir(t, auth)
			for _, cwd := range []string{"backend\\auth\\mobile", "Backend/AUTH/mobile"} {
				_, prefix := runTaskCommand(t, engine, "task-windows", "session-a", "git rev-parse --show-prefix", cwd)
				if !strings.EqualFold(prefix, "mobile/") {
					t.Fatalf("cwd %q ran at %q", cwd, prefix)
				}
			}
		})
	}
}
