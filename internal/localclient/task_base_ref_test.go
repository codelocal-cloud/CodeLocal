package localclient

import (
	"context"
	"fmt"
	"strings"
	"testing"
)

func TestTaskWithBaseRefNeverShowsTheOpenBranch(t *testing.T) {
	for name, first := range map[string]func(*Engine, map[string]any, HandleOptions) (map[string]any, error){
		"read": func(e *Engine, args map[string]any, opts HandleOptions) (map[string]any, error) {
			return e.taskReadFile(context.Background(), args, opts, "backend/auth/login.go", 0, 0)
		},
		"git_diff": func(e *Engine, args map[string]any, opts HandleOptions) (map[string]any, error) {
			args["repository"] = "backend/auth"
			result, err := e.Handle(context.Background(), "git_status", args, opts)
			if err != nil {
				return nil, err
			}
			return result.(map[string]any), nil
		},
	} {
		t.Run(name, func(t *testing.T) {
			engine, _, auth := newMultiRepoEngine(t)
			gitTestRun(t, auth, "branch", "stable")
			gitTestRun(t, auth, "switch", "-qc", "feature/unrelated")
			commitRepoFile(t, auth, "login.go", "feature only\n")
			engine.SetTaskBaseRef("stable")

			result, err := first(engine, taskExecutionArgs("task-base", "session-a"), HandleOptions{SessionID: "session-a"})
			if err != nil {
				t.Fatal(err)
			}
			if text := fmt.Sprint(result); strings.Contains(text, "feature only") || strings.Contains(text, "feature/unrelated") {
				t.Fatalf("task saw the open checkout's branch: %s", text)
			}
			bundle, ok, err := engine.TaskExecutions.Store.Get(engine.WorkspaceKey, "task-base")
			if err != nil || !ok || bundle.RepositoryBindings[0].SourceRef != "stable" {
				t.Fatalf("task not bound at the base ref: %#v %v %v", bundle, ok, err)
			}
		})
	}
}
