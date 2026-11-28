// Command shert-validate runs the M1 through M4 release gates against a built or installed pair.
package main

import (
	"archive/tar"
	"compress/gzip"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
)

func main() {
	platform := "freebsd-" + runtime.GOARCH
	out := flag.String("out", filepath.Join("artifacts", "m1", platform), "M1 output and evidence directory")
	m2Out := flag.String("m2-out", filepath.Join("artifacts", "m2", platform), "M2 evidence directory")
	m3Out := flag.String("m3-out", filepath.Join("artifacts", "m3", platform), "M3 evidence directory")
	m4Out := flag.String("m4-out", filepath.Join("artifacts", "m4", platform), "M4 evidence directory")
	shertBin := flag.String("shert-bin", "", "test an existing Shert binary and its adjacent frontend without rebuilding")
	m1 := flag.Bool("m1", true, "run the M1 gate")
	m2 := flag.Bool("m2", true, "run the M2 gate")
	m3 := flag.Bool("m3", true, "run the M3 guest gate")
	m4 := flag.Bool("m4", true, "run the M4 guest gate")
	flag.Parse()
	if err := validate(*out, *m2Out, *m3Out, *m4Out, *shertBin, *m1, *m2, *m3, *m4); err != nil {
		fmt.Fprintln(os.Stderr, "shert-validate:", err)
		os.Exit(1)
	}
}

// transcript opens dir/validation.log and returns a runner that logs each command to it.
func transcript(dir string) (func(env []string, args ...string) error, func() error, error) {
	if err := os.MkdirAll(dir, 0755); err != nil {
		return nil, nil, err
	}
	file, err := os.Create(filepath.Join(dir, "validation.log"))
	if err != nil {
		return nil, nil, err
	}
	stream := io.MultiWriter(os.Stdout, file)
	run := func(env []string, args ...string) error {
		fmt.Fprintf(stream, "%q\n", args)
		cmd := exec.Command(args[0], args[1:]...)
		cmd.Env = append(os.Environ(), env...)
		cmd.Stdout, cmd.Stderr = stream, stream
		err := cmd.Run()
		if cmd.ProcessState != nil {
			fmt.Fprintf(stream, "exit=%d\n", cmd.ProcessState.ExitCode())
		}
		return err
	}
	return run, file.Close, nil
}

func validate(path, m2Path, m3Path, m4Path, shertBin string, m1, m2, m3, m4 bool) error {
	if runtime.GOOS != "freebsd" || (runtime.GOARCH != "amd64" && runtime.GOARCH != "arm64") || os.Geteuid() != 0 {
		return fmt.Errorf("run as root in a FreeBSD 15.1 amd64 or arm64 guest")
	}
	out, err := filepath.Abs(path)
	if err != nil {
		return err
	}
	run, closeLog, err := transcript(out)
	if err != nil {
		return err
	}
	defer closeLog()
	binary := filepath.Join(out, "shert")
	if shertBin == "" {
		for _, args := range [][]string{
			{"cargo", "test", "--locked"},
			{"go", "test", "./..."},
			{"cargo", "build", "--locked", "--release", "--target-dir", filepath.Join(out, "cargo")},
			{"go", "build", "-trimpath", "-o", filepath.Join(out, "shert-frontend"), "./cmd/shert-dockerfile"},
		} {
			if err := run([]string{"SHERT_M1=0", "SHERT_M2=0", "SHERT_M3=0", "SHERT_M4=0"}, args...); err != nil {
				return err
			}
		}
		if err := os.Rename(filepath.Join(out, "cargo", "release", "shert"), binary); err != nil {
			return err
		}
	} else {
		binary, err = filepath.Abs(shertBin)
		if err != nil {
			return err
		}
		binary, err = filepath.EvalSymlinks(binary)
		if err != nil {
			return fmt.Errorf("resolve Shert binary: %w", err)
		}
	}
	helper := filepath.Join(filepath.Dir(binary), "shert-frontend")
	if _, err := os.Lstat(helper); errors.Is(err, os.ErrNotExist) {
		helper = filepath.Join(filepath.Dir(binary), "shert-dockerfile")
	} else if err != nil {
		return err
	}
	if err := run(nil, "/sbin/sha256", binary, helper); err != nil {
		return err
	}
	// SHERT_M2_HTTPS_URL, when set, passes through to the M2 gate.
	for _, gate := range []struct {
		name, path, timeout string
		enabled             bool
	}{
		{"M1", out, "30m", m1},
		{"M2", m2Path, "90m", m2},
		{"M3", m3Path, "90m", m3},
		{"M4", m4Path, "90m", m4},
	} {
		if !gate.enabled {
			continue
		}
		evidence, err := filepath.Abs(gate.path)
		if err != nil {
			return err
		}
		gateRun, gateClose := run, func() error { return nil }
		if evidence != out {
			gateRun, gateClose, err = transcript(evidence)
			if err != nil {
				return err
			}
		}
		err = gateRun([]string{"SHERT_" + gate.name + "=1", "SHERT_BIN=" + binary, "SHERT_EVIDENCE=" + evidence},
			"go", "test", "-count=1", "-timeout="+gate.timeout, "-run=^Test"+gate.name+"$", "-v", "./validation")
		if err := errors.Join(err, gateClose()); err != nil {
			return err
		}
	}
	if shertBin != "" {
		return nil
	}
	return packagePreview(out)
}

func packagePreview(out string) error {
	name := "shert-freebsd-" + runtime.GOARCH + ".tar.gz"
	file, err := os.CreateTemp(out, "preview-*")
	if err != nil {
		return err
	}
	defer os.Remove(file.Name())
	compressed := gzip.NewWriter(file)
	archive := tar.NewWriter(compressed)
	for _, entry := range []struct{ name, source string }{
		{"shert", "shert"},
		{"shert-dockerfile", "shert-frontend"},
	} {
		if err := writeBinary(archive, entry.name, filepath.Join(out, entry.source)); err != nil {
			return errors.Join(err, archive.Close(), compressed.Close(), file.Close())
		}
	}
	if err := errors.Join(archive.Close(), compressed.Close(), file.Close()); err != nil {
		return err
	}
	return os.Rename(file.Name(), filepath.Join(out, name))
}

func writeBinary(archive *tar.Writer, name, path string) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	info, err := f.Stat()
	if err != nil {
		return err
	}
	header, err := tar.FileInfoHeader(info, "")
	if err != nil {
		return err
	}
	header.Name = name
	if err := archive.WriteHeader(header); err != nil {
		return err
	}
	_, err = io.Copy(archive, f)
	return err
}
