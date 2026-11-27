package compat

import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

const shim = "../../images/alpine-3.24.4/apk"

// stubPkg records its argv and relevant env, simulates pkg writing a repo catalog, and exits
// with $STUB_EXIT.
const stubPkg = `#!/bin/sh
{
	echo "argv=$*"
	echo "cachedir=$PKG_CACHEDIR"
	echo "yes=$ASSUME_ALWAYS_YES"
	[ -d "$PKG_CACHEDIR" ] && echo "cache_existed=1"
} > "$STUB_LOG"
mkdir -p "$PKG_DBDIR/repos" && : > "$PKG_DBDIR/repos/FreeBSD-ports.sqlite"
exit "${STUB_EXIT:-0}"
`

type result struct {
	code   int
	stderr string
	log    map[string]string // nil when pkg was never invoked
	dbdir  string
}

func runApk(t *testing.T, stubExit string, args ...string) result {
	t.Helper()
	dir := t.TempDir()
	bin := filepath.Join(dir, "bin")
	dbdir := filepath.Join(dir, "db")
	logPath := filepath.Join(dir, "pkg.log")
	for _, d := range []string{bin, filepath.Join(dbdir, "repos")} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(bin, "pkg"), []byte(stubPkg), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dbdir, "local.sqlite"), []byte("db"), 0o644); err != nil {
		t.Fatal(err)
	}

	cmd := exec.Command("/bin/sh", append([]string{shim}, args...)...)
	cmd.Env = []string{
		"PATH=" + bin + ":/usr/bin:/bin",
		"TMPDIR=" + dir,
		"PKG_DBDIR=" + dbdir,
		"STUB_LOG=" + logPath,
		"STUB_EXIT=" + stubExit,
	}
	var stderr strings.Builder
	cmd.Stderr = &stderr
	err := cmd.Run()
	res := result{stderr: stderr.String(), dbdir: dbdir}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) {
		res.code = exitErr.ExitCode()
	} else if err != nil {
		t.Fatal(err)
	}

	if data, err := os.ReadFile(logPath); err == nil {
		res.log = map[string]string{}
		for _, line := range strings.Split(strings.TrimSpace(string(data)), "\n") {
			k, v, _ := strings.Cut(line, "=")
			res.log[k] = v
		}
	} else if !os.IsNotExist(err) {
		t.Fatal(err)
	}
	return res
}

func assertCleaned(t *testing.T, r result) {
	t.Helper()
	if r.log["cache_existed"] != "1" {
		t.Errorf("PKG_CACHEDIR %q did not exist while pkg ran", r.log["cachedir"])
	}
	if _, err := os.Stat(r.log["cachedir"]); !os.IsNotExist(err) {
		t.Errorf("cache dir %q not removed: %v", r.log["cachedir"], err)
	}
	if _, err := os.Stat(filepath.Join(r.dbdir, "repos")); !os.IsNotExist(err) {
		t.Errorf("repos dir not removed: %v", err)
	}
	if _, err := os.Stat(filepath.Join(r.dbdir, "local.sqlite")); err != nil {
		t.Errorf("local.sqlite not preserved: %v", err)
	}
}

func TestApkInstallsMappedPackages(t *testing.T) {
	cases := []struct {
		args []string
		want string
	}{
		{[]string{"add", "--no-cache", "curl"}, "curl"},
		{[]string{"add", "--no-cache", "ca-certificates"}, "ca_root_nss"},
		{[]string{"add", "--no-cache", "curl", "ca-certificates"}, "curl ca_root_nss"},
		{[]string{"add", "--no-cache", "ca-certificates", "curl"}, "ca_root_nss curl"},
		{[]string{"add", "curl", "--no-cache", "ca-certificates"}, "curl ca_root_nss"},
		{[]string{"add", "curl", "ca-certificates", "--no-cache"}, "curl ca_root_nss"},
	}
	for _, c := range cases {
		t.Run(strings.Join(c.args, " "), func(t *testing.T) {
			r := runApk(t, "0", c.args...)
			if r.code != 0 {
				t.Fatalf("exit %d, stderr: %s", r.code, r.stderr)
			}
			if r.log == nil {
				t.Fatal("pkg was not invoked")
			}
			if got, want := r.log["argv"], "install -y -r FreeBSD-ports "+c.want; got != want {
				t.Errorf("pkg argv = %q, want %q", got, want)
			}
			if r.log["yes"] != "yes" {
				t.Errorf("ASSUME_ALWAYS_YES = %q", r.log["yes"])
			}
			assertCleaned(t, r)
		})
	}
}

func TestApkRejectsUnsupportedInput(t *testing.T) {
	cases := []struct {
		args    []string
		message string
	}{
		{nil, "missing subcommand"},
		{[]string{"del", "curl"}, "unsupported subcommand 'del'"},
		{[]string{"update"}, "unsupported subcommand 'update'"},
		{[]string{"add", "curl"}, "--no-cache is required"},
		{[]string{"add", "--no-cache"}, "no packages given"},
		{[]string{"add", "--no-cache", "-U", "curl"}, "unsupported option '-U'"},
		{[]string{"add", "--update", "--no-cache", "curl"}, "unsupported option '--update'"},
		{[]string{"add", "--no-cache", "--virtual", "deps", "curl"}, "unsupported option '--virtual'"},
		{[]string{"add", "--no-cache", "-t", "deps", "curl"}, "unsupported option '-t'"},
		{[]string{"add", "--no-cache", "--no-progress", "curl"}, "unsupported option '--no-progress'"},
		{[]string{"add", "--no-cache", "curl", "--"}, "unsupported option '--'"},
		{[]string{"add", "--no-cache", "wget"}, "unsupported package 'wget'"},
		{[]string{"add", "--no-cache", ""}, "unsupported package ''"},
		{[]string{"add", "--no-cache", "curl", "wget"}, "unsupported package 'wget'"},
		{[]string{"add", "--no-cache", "bash", "curl"}, "unsupported package 'bash'"},
		{[]string{"add", "--no-cache", "curl", "curl"}, "duplicate package 'curl'"},
		{[]string{"add", "--no-cache", "curl=8.1"}, "version constraints are not supported: 'curl=8.1'"},
		{[]string{"add", "--no-cache", "curl>8"}, "version constraints are not supported: 'curl>8'"},
		{[]string{"add", "--no-cache", "curl<8"}, "version constraints are not supported: 'curl<8'"},
		{[]string{"add", "--no-cache", "curl~8"}, "version constraints are not supported: 'curl~8'"},
		{[]string{"add", "--no-cache", "curl>=8"}, "version constraints are not supported: 'curl>=8'"},
		{[]string{"add", "--no-cache", "ca-certificates", "curl=8.1"}, "version constraints are not supported"},
	}
	for _, c := range cases {
		t.Run(strings.Join(c.args, " "), func(t *testing.T) {
			r := runApk(t, "0", c.args...)
			if r.code != 1 {
				t.Errorf("exit %d, want 1", r.code)
			}
			if r.log != nil {
				t.Errorf("pkg was invoked: %v", r.log)
			}
			if !strings.Contains(r.stderr, c.message) {
				t.Errorf("stderr %q does not mention %q", r.stderr, c.message)
			}
			if !strings.HasPrefix(r.stderr, "apk: ") {
				t.Errorf("stderr %q lacks apk: prefix", r.stderr)
			}
		})
	}
}

func TestApkPropagatesPkgFailure(t *testing.T) {
	r := runApk(t, "70", "add", "--no-cache", "curl")
	if r.code != 70 {
		t.Fatalf("exit %d, want 70; stderr: %s", r.code, r.stderr)
	}
	if r.log == nil {
		t.Fatal("pkg was not invoked")
	}
	assertCleaned(t, r)
}
