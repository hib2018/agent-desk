package main

import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"
)

type item struct {
	topic   string
	answer  string
	comment bool
}

var errCommentBack = errors.New("comment cancelled")
var errBadEncoding = errors.New("invalid UTF-8")
var errInputTooLong = errors.New("input too long")

const maxCommentBytes = 1 << 20
const maxRequestBytes = 256 << 10
const maxReviewLineBytes = 8 << 20

func parse(r io.Reader) ([]item, error) {
	var items []item
	s := bufio.NewScanner(r)
	s.Buffer(make([]byte, 4096), maxReviewLineBytes)
	for s.Scan() {
		line := strings.TrimSpace(s.Text())
		if line == "" {
			continue
		}
		topic := line
		if !utf8.ValidString(topic) || strings.ContainsRune(topic, utf8.RuneError) || strings.IndexFunc(topic, unicode.IsControl) >= 0 {
			return nil, errors.New("invalid or control character in proposal")
		}
		if topic == "" {
			return nil, errors.New("empty topic")
		}
		if !s.Scan() || strings.TrimSpace(s.Text()) != "Approval/Comment:" {
			return nil, fmt.Errorf("%q: expected empty Approval/Comment: line", topic)
		}
		items = append(items, item{topic: topic})
	}
	if err := s.Err(); err != nil {
		return nil, err
	}
	if len(items) == 0 {
		return nil, errors.New("no items")
	}
	if err := uniqueTopics(items); err != nil {
		return nil, err
	}
	return items, nil
}

func uniqueTopics(items []item) error {
	seen := make(map[string]bool, len(items))
	for _, it := range items {
		if seen[it.topic] {
			return fmt.Errorf("duplicate proposal topic: %q", it.topic)
		}
		seen[it.topic] = true
	}
	return nil
}

func render(items []item) string {
	var b strings.Builder
	for _, item := range items {
		answer := item.answer
		if item.comment {
			answer = "Comment: " + strconv.Quote(answer)
		}
		fmt.Fprintf(&b, "%s\nApproval/Comment:%s\n\n", item.topic, answer)
	}
	return b.String()
}

func proposalPaths(root string) ([]string, error) {
	if err := checkReviewBase(root); err != nil {
		return nil, err
	}
	base := filepath.Join(root, "prop-review-tmp")
	entries, err := os.ReadDir(base)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	var paths []string
	for _, entry := range entries {
		if !entry.IsDir() || !strings.HasPrefix(entry.Name(), "review.") {
			continue
		}
		path := filepath.Join(base, entry.Name(), "proposal.txt")
		info, err := os.Stat(path)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return nil, err
		}
		if !info.IsDir() {
			paths = append(paths, path)
		}
	}
	return paths, nil
}

func unreviewedProposals(root string) ([]string, error) {
	paths, err := proposalPaths(root)
	if err != nil {
		return nil, err
	}
	var candidates []string
	for _, path := range paths {
		if _, err := os.Stat(filepath.Join(filepath.Dir(path), "proposal.review.txt")); err == nil {
			continue
		} else if !errors.Is(err, os.ErrNotExist) {
			return nil, err
		}
		candidates = append(candidates, path)
	}
	return newestFirst(candidates)
}

func newestFirst(paths []string) ([]string, error) {
	type candidate struct {
		path string
		time int64
	}
	var entries []candidate
	for _, path := range paths {
		info, err := os.Stat(path)
		if err != nil {
			return nil, err
		}
		entries = append(entries, candidate{path, info.ModTime().UnixNano()})
	}
	sort.Slice(entries, func(i, j int) bool {
		if entries[i].time == entries[j].time {
			return entries[i].path > entries[j].path
		}
		return entries[i].time > entries[j].time
	})
	ordered := make([]string, len(entries))
	for i, entry := range entries {
		ordered[i] = entry.path
	}
	return ordered, nil
}

func latestProposal(root string) (string, error) {
	paths, err := unreviewedProposals(root)
	if err != nil {
		return "", err
	}
	if len(paths) == 0 {
		return "", errors.New("no unreviewed proposal in prop-review-tmp")
	}
	return paths[0], nil
}

func saveProposal(root string, items []item, parent string) (string, error) {
	return saveProposalWithMetadata(root, items, parent, "", false)
}

func saveProposalWithMetadata(root string, items []item, parent, request string, followup bool) (string, error) {
	return saveProposalWithMode(root, items, parent, request, followup, false)
}

func saveProposalWithMode(root string, items []item, parent, request string, followup, restructure bool) (string, error) {
	return proposalDraft{items: items}.save(root, parent, request, followup, restructure, nil)
}

func validTitle(title string) bool {
	return title != "" && len(title) <= 256 && strings.TrimSpace(title) == title && utf8.ValidString(title) && !strings.ContainsRune(title, utf8.RuneError) && strings.IndexFunc(title, unicode.IsControl) < 0
}

func readTitle(path string) (string, error) {
	data, err := localFile(filepath.Join(filepath.Dir(path), "title.txt"))
	if errors.Is(err, os.ErrNotExist) {
		return "", nil
	}
	if err != nil {
		return "", err
	}
	if !validTitle(string(data)) {
		return "", errors.New("invalid proposal title")
	}
	return string(data), nil
}

func (draft proposalDraft) save(root string, parent, request string, followup, restructure bool, snapshot []byte) (string, error) {
	items := draft.items
	if draft.title != "" && !validTitle(draft.title) {
		return "", errors.New("invalid proposal title")
	}
	if err := checkReviewBase(root); err != nil {
		return "", err
	}
	if restructure && (parent == "" || followup) {
		return "", errors.New("restructure needs a parent and cannot be a followup")
	}
	if err := uniqueTopics(items); err != nil {
		return "", err
	}
	base := filepath.Join(root, "prop-review-tmp")
	if err := os.MkdirAll(base, 0700); err != nil {
		return "", err
	}
	// shortcut: crashes leave this lock, use OS locks if automatic crash recovery is needed.
	lock := filepath.Join(base, ".save.lock")
	if err := os.Mkdir(lock, 0700); err != nil {
		return "", fmt.Errorf("proposal save locked (%s): %w", lock, err)
	}
	defer os.Remove(lock)
	if parent != "" {
		name := filepath.Base(filepath.Dir(parent))
		if filepath.Dir(filepath.Dir(parent)) != base || filepath.Base(parent) != "proposal.txt" || !strings.HasPrefix(name, "review.") || name == "review." {
			return "", errors.New("invalid parent proposal path")
		}
		if _, err := localFile(parent); err != nil {
			return "", fmt.Errorf("invalid parent proposal: %w", err)
		}
		if draft.title == "" {
			title, err := readTitle(parent)
			if err != nil {
				return "", err
			}
			draft.title = title
		}
		paths, err := proposalPaths(root)
		if err != nil {
			return "", err
		}
		for _, path := range paths {
			link, err := parentName(path)
			if err != nil {
				return "", err
			}
			if link == name {
				return "", errors.New("parent proposal is no longer the latest in its chain")
			}
		}
	}
	dir, err := os.MkdirTemp(base, "review.")
	if err != nil {
		return "", err
	}
	var paths []string
	for _, name := range reviewFiles {
		paths = append(paths, filepath.Join(dir, name))
	}
	if err := ensureReviewExcluded(root, paths...); err != nil {
		os.Remove(dir)
		return "", err
	}
	if parent != "" {
		name := filepath.Base(filepath.Dir(parent))
		if err := os.WriteFile(filepath.Join(dir, "parent.txt"), []byte(name+"\n"), 0600); err != nil {
			os.RemoveAll(dir)
			return "", err
		}
	}
	if draft.title != "" {
		if err := os.WriteFile(filepath.Join(dir, "title.txt"), []byte(draft.title), 0600); err != nil {
			os.RemoveAll(dir)
			return "", err
		}
	}
	if request != "" {
		if parent != "" {
			os.RemoveAll(dir)
			return "", errors.New("request belongs to a root proposal")
		}
		if err := os.WriteFile(filepath.Join(dir, "request.txt"), []byte(request), 0600); err != nil {
			os.RemoveAll(dir)
			return "", err
		}
	}
	if followup {
		if parent == "" {
			os.RemoveAll(dir)
			return "", errors.New("followup needs a parent")
		}
		if err := os.WriteFile(filepath.Join(dir, "followup.txt"), []byte("followup\n"), 0600); err != nil {
			os.RemoveAll(dir)
			return "", err
		}
	}
	if restructure {
		if err := os.WriteFile(filepath.Join(dir, "revision.txt"), []byte("restructure\n"), 0600); err != nil {
			os.RemoveAll(dir)
			return "", err
		}
	}
	if snapshot != nil {
		if err := os.WriteFile(filepath.Join(dir, "issue.json"), snapshot, 0600); err != nil {
			os.RemoveAll(dir)
			return "", err
		}
	}
	path := filepath.Join(dir, "proposal.txt")
	if err := os.WriteFile(path, []byte(render(items)), 0600); err != nil {
		os.RemoveAll(dir)
		return "", err
	}
	return path, nil
}

func revisableProposals(root string) ([]string, error) {
	paths, err := proposalPaths(root)
	if err != nil {
		return nil, err
	}
	children := make(map[string]bool)
	for _, path := range paths {
		link, err := os.ReadFile(filepath.Join(filepath.Dir(path), "parent.txt"))
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return nil, err
		}
		name := strings.TrimSuffix(string(link), "\n")
		if !strings.HasPrefix(name, "review.") || name == "review." || string(link) != name+"\n" || filepath.Base(name) != name {
			return nil, fmt.Errorf("invalid parent.txt beside %s", path)
		}
		children[name] = true
	}
	var candidates []string
	for _, path := range paths {
		if children[filepath.Base(filepath.Dir(path))] {
			continue
		}
		if _, err := os.Stat(filepath.Join(filepath.Dir(path), "proposal.review.txt")); errors.Is(err, os.ErrNotExist) {
			continue
		} else if err != nil {
			return nil, err
		}
		items, err := readReviewedProposal(path)
		if err != nil {
			return nil, fmt.Errorf("%s: %w", path, err)
		}
		for _, it := range items {
			if it.comment {
				candidates = append(candidates, path)
				break
			}
		}
	}
	return newestFirst(candidates)
}

func resolveRevisionPath(root, input string) (string, error) {
	if err := checkReviewBase(root); err != nil {
		return "", err
	}
	abs, err := filepath.Abs(input)
	if err != nil {
		return "", err
	}
	base, err := filepath.EvalSymlinks(filepath.Join(root, "prop-review-tmp"))
	if err != nil {
		return "", fmt.Errorf("no prop-review-tmp in repository: %w", err)
	}
	resolved, err := filepath.EvalSymlinks(abs)
	if err != nil {
		return "", fmt.Errorf("revision proposal not found: %w", err)
	}
	name := filepath.Base(filepath.Dir(resolved))
	if filepath.Base(resolved) != "proposal.txt" || !strings.HasPrefix(name, "review.") || name == "review." || filepath.Dir(filepath.Dir(resolved)) != base {
		return "", errors.New("revision path must be this repository's prop-review-tmp/review.*/proposal.txt")
	}
	return filepath.Join(root, "prop-review-tmp", name, "proposal.txt"), nil
}

func reviewedProposal(root string) (string, []item, error) {
	paths, err := proposalPaths(root)
	if err != nil {
		return "", nil, err
	}
	var latest string
	var latestTime int64
	for _, path := range paths {
		if _, err := os.Stat(filepath.Join(filepath.Dir(path), "proposal.review.txt")); err != nil {
			continue
		}
		info, err := os.Stat(path)
		if err != nil {
			return "", nil, err
		}
		if latest == "" || info.ModTime().UnixNano() > latestTime || info.ModTime().UnixNano() == latestTime && path > latest {
			latest, latestTime = path, info.ModTime().UnixNano()
		}
	}
	if latest == "" {
		return "", nil, errors.New("no reviewed proposal in prop-review-tmp")
	}
	items, err := readReviewedProposal(latest)
	return latest, items, err
}

func readReviewedProposal(path string) ([]item, error) {
	original, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	items, err := parse(original)
	original.Close()
	if err != nil {
		return nil, err
	}
	result, err := os.ReadFile(filepath.Join(filepath.Dir(path), "proposal.review.txt"))
	if err != nil {
		return nil, err
	}
	// Match the whole result to its original before sending comments to the engine.
	var expected strings.Builder
	s := bufio.NewScanner(strings.NewReader(string(result)))
	s.Buffer(make([]byte, 4096), maxReviewLineBytes)
	for i := range items {
		if !s.Scan() || s.Text() != items[i].topic || !s.Scan() {
			return nil, errors.New("review result does not match proposal")
		}
		line := s.Text()
		prefix := "Approval/Comment:"
		if !strings.HasPrefix(line, prefix) {
			return nil, errors.New("invalid review result")
		}
		answer := strings.TrimPrefix(line, prefix)
		switch {
		case answer == "Approved":
			items[i].answer = "Approved"
		case answer == "":
		case strings.HasPrefix(answer, "Comment: "):
			comment, err := strconv.Unquote(strings.TrimPrefix(answer, "Comment: "))
			if err != nil || comment == "" {
				return nil, errors.New("invalid review comment")
			}
			items[i].answer, items[i].comment = comment, true
		default:
			return nil, errors.New("invalid review answer")
		}
		fmt.Fprintf(&expected, "%s\n%s%s\n\n", items[i].topic, prefix, answer)
		if i < len(items)-1 && (!s.Scan() || s.Text() != "") {
			return nil, errors.New("invalid review separator")
		}
	}
	if s.Err() != nil || expected.String() != string(result) {
		return nil, errors.New("invalid review result")
	}
	return items, nil
}

// rootRequest prefers the validated snapshot over the redundant saved title.
// Legacy proposals still use their complete, original request text.
func rootRequest(path string) (string, *githubIssue, error) {
	issue, err := readIssueSnapshot(path)
	if err != nil {
		return "", nil, err
	}
	if issue != nil {
		return issue.Title, issue, nil
	}
	request, err := localFile(filepath.Join(filepath.Dir(path), "request.txt"))
	if err != nil {
		return "", nil, err
	}
	if len(request) == 0 || len(request) > maxRequestBytes {
		return "", nil, errors.New("invalid root request/title")
	}
	return string(request), nil, nil
}

// proposalRoot follows only local review-directory links, never symlinked dirs.
func proposalRoot(path string) (string, error) {
	base := filepath.Dir(filepath.Dir(path))
	visited := make(map[string]bool)
	for {
		if visited[path] {
			return "", errors.New("cyclic review history")
		}
		visited[path] = true
		info, err := os.Lstat(filepath.Dir(path))
		if err != nil {
			return "", err
		}
		if !info.IsDir() {
			return "", fmt.Errorf("unsafe review directory: %s", filepath.Dir(path))
		}
		if _, err := localFile(path); err != nil {
			return "", err
		}
		parent, err := parentName(path)
		if err != nil {
			return "", err
		}
		if parent == "" {
			return path, nil
		}
		path = filepath.Join(base, parent, "proposal.txt")
	}
}

func proposalDisplayName(path, missingRequestLabel string) (string, error) {
	root, err := proposalRoot(path)
	if err != nil {
		return "", err
	}
	request, _, err := rootRequest(root)
	if errors.Is(err, os.ErrNotExist) {
		request = missingRequestLabel
	} else if err != nil {
		return "", err
	}
	if err == nil {
		if title, err := readTitle(path); err != nil || title != "" {
			return title, err
		}
	}
	label := []rune(strings.SplitN(request, "\n", 2)[0])
	if len(label) > 100 {
		label = append(label[:100], '…')
	}
	return string(label), nil
}
