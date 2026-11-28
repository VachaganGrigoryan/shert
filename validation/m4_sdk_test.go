package validation

import (
	"bytes"
	"context"
	"encoding/json"
	"net"
	"net/http"
	"runtime"
	"strings"
	"time"

	"github.com/moby/moby/api/pkg/stdcopy"
	"github.com/moby/moby/api/types/container"
	"github.com/moby/moby/api/types/events"
	"github.com/moby/moby/client"
)

func (g m4Gate) sdkLifecycle() {
	t := g.t
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	sdk, err := client.New(client.WithHost("unix://" + g.socket))
	must(t, err)
	defer sdk.Close()

	version, err := sdk.ServerVersion(ctx, client.ServerVersionOptions{})
	must(t, err)
	if sdk.ClientVersion() != "1.44" || version.APIVersion != "1.44" || version.MinAPIVersion != "1.44" ||
		version.Os != "freebsd" || version.Arch != runtime.GOARCH || !strings.Contains(strings.ToLower(version.Platform.Name), "shert") {
		t.Fatalf("incorrect negotiated version %q: %+v", sdk.ClientVersion(), version)
	}
	g.logf("Moby Go SDK negotiated %s against %+v", sdk.ClientVersion(), version)

	httpClient := &http.Client{Transport: &http.Transport{
		DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
			return (&net.Dialer{}).DialContext(ctx, "unix", g.socket)
		},
	}}
	defer httpClient.CloseIdleConnections()
	g.sdkError(ctx, httpClient, "/v1.43/version", http.StatusBadRequest)
	g.sdkError(ctx, httpClient, "/v1.44/containers/m4-missing/json", http.StatusNotFound)

	eventContext, endEvents := context.WithCancel(ctx)
	defer endEvents()
	lifecycle := sdk.Events(eventContext, client.EventsListOptions{
		Since:   time.Now().UTC().Format(time.RFC3339Nano),
		Filters: make(client.Filters).Add("type", "container").Add("label", "shert.m4.test=attach"),
	})
	const name = "m4-sdk-short"
	created, err := sdk.ContainerCreate(ctx, client.ContainerCreateOptions{
		Name:  name,
		Image: m4Image,
		Config: &container.Config{
			Cmd:    []string{"/fixture", "short"},
			Labels: map[string]string{"shert.m4.test": "attach"},
		},
	})
	must(t, err)
	removed := false
	defer func() {
		if !removed {
			cleanup, end := context.WithTimeout(context.Background(), 15*time.Second)
			defer end()
			if _, err := sdk.ContainerRemove(cleanup, created.ID, client.ContainerRemoveOptions{Force: true}); err != nil {
				t.Errorf("SDK cleanup failed: %v", err)
			}
		}
	}()

	attach, err := sdk.ContainerAttach(ctx, created.ID, client.ContainerAttachOptions{
		Stream: true,
		Stdout: true,
		Stderr: true,
	})
	must(t, err)
	defer attach.Close()
	must(t, attach.Conn.SetReadDeadline(time.Now().Add(45*time.Second)))
	_, err = sdk.ContainerStart(ctx, created.ID, client.ContainerStartOptions{})
	must(t, err)

	var output, diagnostics bytes.Buffer
	_, err = stdcopy.StdCopy(&output, &diagnostics, attach.Reader)
	must(t, err)
	if output.String() != "short-out\n" || diagnostics.String() != "short-err\n" {
		t.Fatalf("pre-start SDK attach lost or mixed bytes: %q %q", &output, &diagnostics)
	}
	wait := sdk.ContainerWait(ctx, created.ID, client.ContainerWaitOptions{})
	select {
	case result := <-wait.Result:
		if result.StatusCode != 13 || result.Error != nil {
			t.Fatalf("SDK Wait returned %+v", result)
		}
	case err := <-wait.Error:
		t.Fatal(err)
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}

	output.Reset()
	diagnostics.Reset()
	logs, err := sdk.ContainerLogs(ctx, created.ID, client.ContainerLogsOptions{ShowStdout: true, ShowStderr: true})
	must(t, err)
	defer logs.Close()
	_, err = stdcopy.StdCopy(&output, &diagnostics, logs)
	must(t, err)
	if output.String() != "short-out\n" || diagnostics.String() != "short-err\n" {
		t.Fatalf("SDK logs lost or mixed bytes: %q %q", &output, &diagnostics)
	}

	_, err = sdk.ContainerRemove(ctx, created.ID, client.ContainerRemoveOptions{})
	must(t, err)
	removed = true
	for _, expected := range []events.Action{events.ActionCreate, events.ActionStart, events.ActionDie, events.ActionDestroy} {
		select {
		case event := <-lifecycle.Messages:
			g.logf("SDK event %s %s %+v", event.Type, event.Action, event.Actor)
			if event.Action != expected || event.Actor.ID != created.ID ||
				event.Actor.Attributes["shert.m4.test"] != "attach" || event.TimeNano == 0 {
				t.Fatalf("SDK event action %s expected for %s, got %+v", expected, created.ID, event)
			}
			if expected == events.ActionDie && event.Actor.Attributes["exitCode"] != "13" {
				t.Fatalf("SDK die event reports incorrect exit code: %+v", event)
			}
		case err := <-lifecycle.Err:
			t.Fatal(err)
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		}
	}
	g.logf("Moby Go SDK pre-start attach, post-exit logs, wait status and lifecycle event sequence passed")
}

func (g m4Gate) sdkError(ctx context.Context, httpClient *http.Client, path string, status int) {
	g.t.Helper()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, "http://shert.localhost"+path, nil)
	must(g.t, err)
	res, err := httpClient.Do(req)
	must(g.t, err)
	defer res.Body.Close()
	var body struct {
		Message string `json:"message"`
	}
	must(g.t, json.NewDecoder(res.Body).Decode(&body))
	g.logf("%s %s -> HTTP %d message=%q", req.Method, path, res.StatusCode, body.Message)
	if res.StatusCode != status || body.Message == "" {
		g.t.Fatalf("%s returned HTTP %d with %+v, want HTTP %d with a nonempty message", path, res.StatusCode, body, status)
	}
}
