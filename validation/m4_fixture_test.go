package validation

import (
	"fmt"
	"path/filepath"
	"strconv"
	"strings"
)

const m4Image = "shert-m4-fixture:1"

func (m m4Gate) buildContext() string {
	m.t.Helper()
	ctx := m.t.TempDir()
	write(m.t, ctx, "fixture.go", m4FixtureSource)
	m.check(0, "/usr/bin/env", "CGO_ENABLED=0", "go", "build", "-trimpath",
		"-o", filepath.Join(ctx, "fixture"), filepath.Join(ctx, "fixture.go"))
	write(m.t, ctx, "etc/m4-fixture", "resolver injection directory\n")
	write(m.t, ctx, "Dockerfile", "FROM scratch AS fixture\nCOPY fixture /fixture\nCOPY etc/ /etc/\n")
	write(m.t, ctx, "Shertfile", "M4 Compose should choose Dockerfile by default\n")
	return ctx
}

func m4Stack(ctx string, port int, variant string) string {
	build := ""
	if ctx != "" {
		build = fmt.Sprintf("    build:\n      context: %s\n      target: fixture\n", strconv.Quote(ctx))
	}
	return fmt.Sprintf(`services:
  backend:
    image: %s
%s    command: ["/fixture", "backend"]
    environment:
      VARIANT: %s
    volumes:
      - data:/data
    networks:
      default:
        aliases: [backend-dns]
  web:
    image: %s
    command: ["/fixture", "web"]
    depends_on:
      - backend
    ports:
      - "127.0.0.1:%d:8080"
volumes:
  data:
`, m4Image, build, strconv.Quote(variant), m4Image, port)
}

func m4Needle(text string, words ...string) bool {
	for _, word := range words {
		if !strings.Contains(text, word) {
			return false
		}
	}
	return true
}

const m4FixtureSource = `package main

import (
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
)

func main() {
	role := os.Args[1]
	if role == "exec" {
		fmt.Println("exec-out")
		fmt.Fprintln(os.Stderr, "exec-err")
		os.Exit(19)
	}
	if role == "short" {
		fmt.Println("short-out")
		fmt.Fprintln(os.Stderr, "short-err")
		os.Exit(13)
	}
	signals := make(chan os.Signal, 1)
	signal.Notify(signals, syscall.SIGTERM)
	go func() {
		<-signals
		fmt.Println(role + "-stop")
		os.Exit(0)
	}()
	fmt.Println(role + "-startup-out")
	fmt.Fprintln(os.Stderr, role + "-startup-err")
	if role == "idle" {
		for {
			time.Sleep(time.Hour)
		}
	}

	mux := http.NewServeMux()
	switch role {
	case "backend":
		var lock sync.Mutex
		mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
			lock.Lock()
			defer lock.Unlock()
			data, err := os.ReadFile("/data/count")
			if err != nil && !os.IsNotExist(err) {
				http.Error(w, err.Error(), 500)
				return
			}
			count, _ := strconv.Atoi(string(data))
			if r.URL.Path == "/visit" {
				count++
				if err := os.WriteFile("/data/count", []byte(strconv.Itoa(count)), 0644); err != nil {
					http.Error(w, err.Error(), 500)
					return
				}
				fmt.Println(role + "-visit")
				fmt.Fprintln(os.Stderr, role + "-visit-err")
			}
			if r.URL.Path == "/shutdown" {
				defer stopSoon()
			}
			fmt.Fprintf(w, "backend:%s:%d", os.Getenv("VARIANT"), count)
		})
	case "web":
		mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
			if _, err := net.LookupHost("backend"); err != nil {
				http.Error(w, "service name: " + err.Error(), 503)
				return
			}
			remote := &http.Client{Timeout: time.Second, Transport: &http.Transport{DisableKeepAlives: true}}
			response, err := remote.Get("http://backend-dns:8080" + r.URL.Path)
			if err != nil {
				http.Error(w, "service alias: " + err.Error(), 503)
				return
			}
			defer response.Body.Close()
			body, err := io.ReadAll(response.Body)
			if err != nil {
				http.Error(w, err.Error(), 502)
				return
			}
			if r.URL.Path == "/visit" {
				fmt.Println(role + "-visit")
				fmt.Fprintln(os.Stderr, role + "-visit-err")
			}
			if r.URL.Path == "/shutdown" && response.StatusCode == 200 {
				defer stopSoon()
			}
			w.WriteHeader(response.StatusCode)
			fmt.Fprint(w, "web>" + strings.TrimSpace(string(body)))
		})
	default:
		log.Fatalf("unknown role %q", role)
	}
	log.Fatal(http.ListenAndServe("0.0.0.0:8080", mux))
}

func stopSoon() {
	time.AfterFunc(time.Second, func() { os.Exit(0) })
}
`
