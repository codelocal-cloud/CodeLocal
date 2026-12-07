package localclient

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func runGitAttributionTest(t *testing.T, dir string, args ...string) string {
	t.Helper()
	gitArgs := append([]string{"-c", "commit.gpgsign=false"}, args...)
	cmd := exec.Command("git", gitArgs...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(),
		"GIT_AUTHOR_NAME=Human Author",
		"GIT_AUTHOR_EMAIL=human@example.com",
		"GIT_COMMITTER_NAME=Human Author",
		"GIT_COMMITTER_EMAIL=human@example.com",
		"GIT_TERMINAL_PROMPT=0",
	)
	output, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v failed: %v\n%s", args, err, output)
	}
	return string(output)
}

func TestAppendGitCoAuthorCommitPreservesHumanAuthor(t *testing.T) {
	repo := t.TempDir()
	runGitAttributionTest(t, repo, "init", "-q")
	if err := os.WriteFile(filepath.Join(repo, "feature.txt"), []byte("feature\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitAttributionTest(t, repo, "add", "feature.txt")

	args, status, err := appendGitCoAuthor(
		[]string{"commit", "-m", "feat: add feature"},
		"CodeLocal AI",
		"codelocal-bot@example.com",
	)
	if err != nil {
		t.Fatal(err)
	}
	if status != "added" {
		t.Fatalf("co-author status = %q, want added", status)
	}
	if !strings.Contains(args[2], "Co-authored-by: CodeLocal AI <codelocal-bot@example.com>") {
		t.Fatalf("commit message missing CodeLocal trailer: %q", args[2])
	}
	runGitAttributionTest(t, repo, args...)
	parsed := runGitAttributionTest(t, repo, "log", "-1", "--format=%(trailers:key=Co-authored-by)")
	if !strings.Contains(parsed, "Co-authored-by: CodeLocal AI <codelocal-bot@example.com>") {
		t.Fatalf("Git did not recognize the co-author trailer: %q", parsed)
	}

	commit := runGitAttributionTest(t, repo, "show", "-s", "--format=%an <%ae>%n%B", "HEAD")
	if !strings.Contains(commit, "Human Author <human@example.com>") {
		t.Fatalf("CodeLocal changed the human Git author: %q", commit)
	}
	if !strings.Contains(commit, "Co-authored-by: CodeLocal AI <codelocal-bot@example.com>") {
		t.Fatalf("Git commit does not contain the CodeLocal co-author trailer: %q", commit)
	}
}

func TestAppendGitCoAuthorAddsToExistingTrailerBlock(t *testing.T) {
	message := "feat: update agent\n\nImplementation details\n\nCo-authored-by: Claude <claude@example.com>"
	args, status, err := appendGitCoAuthor(
		[]string{"commit", "-m", message},
		"CodeLocal AI",
		"codelocal-bot@example.com",
	)
	if err != nil {
		t.Fatal(err)
	}
	if status != "added" {
		t.Fatalf("co-author status = %q, want added", status)
	}
	want := "Co-authored-by: Claude <claude@example.com>\nCo-authored-by: CodeLocal AI <codelocal-bot@example.com>"
	if !strings.Contains(args[2], want) {
		t.Fatalf("existing trailer block was not preserved: %q", args[2])
	}
}

func TestAppendGitCoAuthorDoesNotDuplicateEmail(t *testing.T) {
	message := "fix: improve runtime\n\nCo-authored-by: CodeLocal AI <" + defaultGitCoAuthorEmail + ">"
	args := []string{"commit", "-m", message}
	got, status, err := appendGitCoAuthor(args, "CodeLocal AI", defaultGitCoAuthorEmail)
	if err != nil {
		t.Fatal(err)
	}
	if status != "already_present" {
		t.Fatalf("co-author status = %q, want already_present", status)
	}
	if got[2] != message {
		t.Fatalf("existing trailer was changed: %q", got[2])
	}
}

func TestAppendGitCoAuthorSeparatesSubjectAndIgnoresBodyMention(t *testing.T) {
	trailer := "Co-authored-by: CodeLocal AI <" + defaultGitCoAuthorEmail + ">"
	for _, message := range []string{"feat: update", "fix: update\n\n" + trailer + "\n\nExample text"} {
		args, status, err := appendGitCoAuthor([]string{"commit", "-m", message}, defaultGitCoAuthor, defaultGitCoAuthorEmail)
		if err != nil || status != "added" || args[2] != message+"\n\n"+trailer {
			t.Fatalf("invalid attribution: %v %q %v", args, status, err)
		}
	}
}

func TestAppendGitCoAuthorWithoutEmailKeepsCommitCompatible(t *testing.T) {
	args := []string{"commit", "-m", "fix: keep existing behavior"}
	got, status, err := appendGitCoAuthor(args, "CodeLocal AI", "")
	if err != nil {
		t.Fatal(err)
	}
	if status != "not_configured" {
		t.Fatalf("co-author status = %q, want not_configured", status)
	}
	if got[2] != args[2] {
		t.Fatalf("commit message changed without a configured bot email: %#v", got)
	}
}

func TestAppendGitCoAuthorRejectsHeaderInjection(t *testing.T) {
	for _, test := range []struct {
		name  string
		email string
	}{
		{name: "CodeLocal AI\nCo-authored-by: attacker", email: "bot@example.com"},
		{name: "CodeLocal AI", email: "bot@example.com\nCo-authored-by: attacker <attacker@example.com>"},
		{name: "CodeLocal AI", email: "not-an-email"},
	} {
		if _, _, err := appendGitCoAuthor([]string{"commit", "-m", "feat: test"}, test.name, test.email); err == nil {
			t.Fatalf("unsafe identity was accepted: name=%q email=%q", test.name, test.email)
		}
	}
}

func TestGitCoAuthorIdentityPrefersWorkspaceRuntimeConfig(t *testing.T) {
	t.Setenv(gitCoAuthorNameEnv, "Host CodeLocal")
	t.Setenv(gitCoAuthorEmailEnv, "host@example.com")
	engine := &Engine{runtimeEnv: map[string]string{
		gitCoAuthorNameEnv:  "Workspace CodeLocal",
		gitCoAuthorEmailEnv: "workspace@example.com",
	}}

	name, email := engine.gitCoAuthorIdentity("")
	if name != "Workspace CodeLocal" || email != "workspace@example.com" {
		t.Fatalf("runtime identity = %q <%s>, want workspace configuration", name, email)
	}
}

func TestGitCoAuthorIdentityDefaultsToGitHubAppBot(t *testing.T) {
	t.Setenv(gitCoAuthorNameEnv, "")
	t.Setenv(gitCoAuthorEmailEnv, "")
	t.Setenv("GIT_CONFIG_GLOBAL", filepath.Join(t.TempDir(), "missing.gitconfig"))
	t.Setenv("GIT_CONFIG_NOSYSTEM", "1")

	name, email := (&Engine{}).gitCoAuthorIdentity(t.TempDir())
	if name != "CodeLocal AI" || email != defaultGitCoAuthorEmail {
		t.Fatalf("default co-author = %q <%s>, want CodeLocal AI GitHub App bot", name, email)
	}

	args, status, err := appendGitCoAuthor([]string{"commit", "-m", "feat: add default attribution"}, name, email)
	if err != nil {
		t.Fatal(err)
	}
	if status != "added" || !strings.Contains(args[2], "Co-authored-by: CodeLocal AI <"+defaultGitCoAuthorEmail+">") {
		t.Fatalf("default GitHub App trailer not added: status=%q message=%q", status, args[2])
	}
}

func TestGitCoAuthorIdentityUsesGlobalConfigAndLocalOverrides(t *testing.T) {
	repo := t.TempDir()
	runGitAttributionTest(t, repo, "init", "-q")
	globalConfig := filepath.Join(t.TempDir(), "global.gitconfig")
	t.Setenv("GIT_CONFIG_GLOBAL", globalConfig)
	t.Setenv("GIT_CONFIG_NOSYSTEM", "1")

	runGitAttributionTest(t, repo, "config", "--global", gitCoAuthorNameConfig, "Global CodeLocal")
	runGitAttributionTest(t, repo, "config", "--global", gitCoAuthorEmailConfig, "global@example.com")

	engine := &Engine{}
	name, email := engine.gitCoAuthorIdentity(repo)
	if name != "Global CodeLocal" || email != "global@example.com" {
		t.Fatalf("global identity = %q <%s>, want global Git config", name, email)
	}

	runGitAttributionTest(t, repo, "config", "--local", gitCoAuthorNameConfig, "Repository CodeLocal")
	name, email = engine.gitCoAuthorIdentity(repo)
	if name != "Repository CodeLocal" || email != "global@example.com" {
		t.Fatalf("local-over-global identity = %q <%s>, want local name and global email", name, email)
	}
}

func TestGitCoAuthorIdentityUsesEnvironmentAsFallback(t *testing.T) {
	t.Setenv(gitCoAuthorNameEnv, "Environment CodeLocal")
	t.Setenv(gitCoAuthorEmailEnv, "environment@example.com")
	engine := &Engine{}

	name, email := engine.gitCoAuthorIdentity(t.TempDir())
	if name != "Environment CodeLocal" || email != "environment@example.com" {
		t.Fatalf("environment identity = %q <%s>, want environment fallback", name, email)
	}
}
