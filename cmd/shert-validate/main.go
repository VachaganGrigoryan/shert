// Command shert-validate builds the M1 preview and runs its release gates.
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
	out := flag.String("out", filepath.Join("artifacts", "m1", "freebsd-"+runtime.GOARCH), "output and evidence directory")
	flag.Parse()
	if err := validate(*out); err != nil {
		fmt.Fprintln(os.Stderr, "shert-validate:", err)
		os.Exit(1)
	}
}

func validate(path string) error {
	if runtime.GOOS != "freebsd" || (runtime.GOARCH != "amd64" && runtime.GOARCH != "arm64") || os.Geteuid() != 0 {
		return fmt.Errorf("run as root in a FreeBSD 15.1 amd64 or arm64 guest")
	}
	out, err := filepath.Abs(path)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(out, 0755); err != nil {
		return err
	}
	transcript, err := os.Create(filepath.Join(out, "validation.log"))
	if err != nil {
		return err
	}
	defer transcript.Close()
	stream := io.MultiWriter(os.Stdout, transcript)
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
	for _, args := range [][]string{
		{"cargo", "test", "--locked"},
		{"go", "test", "./..."},
		{"cargo", "build", "--locked", "--release", "--target-dir", filepath.Join(out, "cargo")},
		{"go", "build", "-trimpath", "-o", filepath.Join(out, "shert-dockerfile"), "./cmd/shert-dockerfile"},
	} {
		if err := run([]string{"SHERT_M1=0"}, args...); err != nil {
			return err
		}
	}
	binary := filepath.Join(out, "shert")
	if err := os.Rename(filepath.Join(out, "cargo", "release", "shert"), binary); err != nil {
		return err
	}
	if err := run([]string{"SHERT_M1=1", "SHERT_BIN=" + binary, "SHERT_EVIDENCE=" + out},
		"go", "test", "-count=1", "-timeout=30m", "-run=^TestM1$", "-v", "./validation"); err != nil {
		return err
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
	for _, name := range []string{"shert", "shert-dockerfile"} {
		if err := writeBinary(archive, filepath.Join(out, name)); err != nil {
			return errors.Join(err, archive.Close(), compressed.Close(), file.Close())
		}
	}
	if err := errors.Join(archive.Close(), compressed.Close(), file.Close()); err != nil {
		return err
	}
	return os.Rename(file.Name(), filepath.Join(out, name))
}

func writeBinary(archive *tar.Writer, path string) error {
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
	if err := archive.WriteHeader(header); err != nil {
		return err
	}
	_, err = io.Copy(archive, f)
	return err
}
