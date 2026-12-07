package localclient

import (
	"fmt"
	"net/mail"
	"os"
	"regexp"
	"strings"
)

const (
	gitCoAuthorNameConfig   = "codelocal.coAuthorName"
	gitCoAuthorEmailConfig  = "codelocal.coAuthorEmail"
	gitCoAuthorNameEnv      = "CODELOCAL_GIT_COAUTHOR_NAME"
	gitCoAuthorEmailEnv     = "CODELOCAL_GIT_COAUTHOR_EMAIL"
	defaultGitCoAuthor      = "CodeLocal AI"
	defaultGitCoAuthorEmail = "366077135+codelocal-ai[bot]@users.noreply.github.com"
)

var (
	gitTrailerLine      = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9-]*:[ \t]+\S.*$`)
	githubAppBotEmail   = regexp.MustCompile("(?i)^[0-9]+\\+[a-z0-9][a-z0-9-]*\\[bot\\]@users\\.noreply\\.github\\.com$")
	githubAppBotTrailer = regexp.MustCompile("(?i)^[^<>\\r\\n]+[ \\t]+<([0-9]+\\+[a-z0-9][a-z0-9-]*\\[bot\\]@users\\.noreply\\.github\\.com)>$")
)

// gitConfigValue uses Git's own config resolution, so repository-local values
// override global values without CodeLocal maintaining a second config store.
func gitConfigValue(root, key string) string {
	result, err := runGit(root, "config", "--get", key)
	if err != nil || result == nil {
		return ""
	}
	exitCode, _ := result["exitCode"].(int)
	if exitCode != 0 {
		return ""
	}
	return strings.TrimSpace(asString(result["stdout"]))
}

// gitCoAuthorIdentity resolves explicit workspace settings first, then the
// target repository's local/global Git config, then legacy environment values.
func (e *Engine) gitCoAuthorIdentity(root string) (string, string) {
	e.mu.Lock()
	name := strings.TrimSpace(e.runtimeEnv[gitCoAuthorNameEnv])
	email := strings.TrimSpace(e.runtimeEnv[gitCoAuthorEmailEnv])
	e.mu.Unlock()

	if name == "" {
		name = gitConfigValue(root, gitCoAuthorNameConfig)
	}
	if email == "" {
		email = gitConfigValue(root, gitCoAuthorEmailConfig)
	}
	if name == "" {
		name = strings.TrimSpace(os.Getenv(gitCoAuthorNameEnv))
	}
	if email == "" {
		email = strings.TrimSpace(os.Getenv(gitCoAuthorEmailEnv))
	}
	if name == "" {
		name = defaultGitCoAuthor
	}
	if email == "" {
		email = defaultGitCoAuthorEmail
	}
	return name, email
}

func appendGitCoAuthor(args []string, name, email string) ([]string, string, error) {
	if len(args) == 0 || args[0] != "commit" {
		return args, "", nil
	}

	messageIndex := -1
	for index := 1; index < len(args)-1; index++ {
		if args[index] == "-m" {
			messageIndex = index + 1
		}
	}
	if messageIndex < 0 {
		return args, "", nil
	}
	if strings.TrimSpace(email) == "" {
		return args, "not_configured", nil
	}

	trailer, err := formatGitCoAuthorTrailer(name, email)
	if err != nil {
		return nil, "", err
	}
	if hasGitCoAuthor(args[messageIndex], email) {
		return args, "already_present", nil
	}

	updated := append([]string(nil), args...)
	updated[messageIndex] = appendGitTrailer(updated[messageIndex], trailer)
	return updated, "added", nil
}

func formatGitCoAuthorTrailer(name, email string) (string, error) {
	name = strings.TrimSpace(name)
	email = strings.TrimSpace(email)
	if name == "" {
		name = defaultGitCoAuthor
	}
	if len(name) > 100 || strings.ContainsAny(name, "\r\n<>") {
		return "", fmt.Errorf("%s must be a single-line display name", gitCoAuthorNameEnv)
	}
	if len(email) > 254 || strings.ContainsAny(email, "\r\n<> \t") {
		return "", fmt.Errorf("%s must be a single email address", gitCoAuthorEmailEnv)
	}
	if !validGitCoAuthorEmail(email) {
		return "", fmt.Errorf("%s must be a single email address", gitCoAuthorEmailEnv)
	}
	return fmt.Sprintf("Co-authored-by: %s <%s>", name, email), nil
}

func validGitCoAuthorEmail(email string) bool {
	if githubAppBotEmail.MatchString(email) {
		return true
	}
	parsed, err := mail.ParseAddress(email)
	return err == nil && parsed.Address == email && parsed.Name == ""
}

func hasGitCoAuthor(message, email string) bool {
	for _, line := range gitTrailerBlock(message) {
		line = strings.TrimSpace(line)
		colon := strings.IndexByte(line, ':')
		if colon < 0 || !strings.EqualFold(strings.TrimSpace(line[:colon]), "Co-authored-by") {
			continue
		}
		if strings.EqualFold(gitCoAuthorAddress(strings.TrimSpace(line[colon+1:])), email) {
			return true
		}
	}
	return false
}

func gitCoAuthorAddress(value string) string {
	parsed, err := mail.ParseAddress(value)
	if err == nil {
		return parsed.Address
	}
	match := githubAppBotTrailer.FindStringSubmatch(value)
	if len(match) == 2 {
		return match[1]
	}
	return ""
}

func appendGitTrailer(message, trailer string) string {
	message = strings.TrimRight(message, "\r\n")
	if message == "" {
		return trailer
	}

	separator := "\n\n"
	if len(gitTrailerBlock(message)) > 0 {
		separator = "\n"
	}
	return message + separator + trailer
}

// A trailer block follows a nonempty subject/body separated by a blank line.
// A conventional commit subject such as "feat: title" is not a trailer.
func gitTrailerBlock(message string) []string {
	lines := strings.Split(strings.TrimSpace(message), "\n")
	start := len(lines) - 1
	for start >= 0 && strings.TrimSpace(lines[start]) != "" {
		start--
	}
	if start < 1 || start+1 >= len(lines) {
		return nil
	}
	block := lines[start+1:]
	for _, line := range block {
		if !gitTrailerLine.MatchString(strings.TrimSpace(line)) {
			return nil
		}
	}
	return block
}
