package validation

import (
	"context"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

// peerNetwork exercises real ingress through a VNET peer on an epair. A
// connection initiated by the guest itself would exercise the relay instead.
func (g gate) peerNetwork(baseRef string) {
	t := g.t
	const (
		targetName = "m3-peer-service"
		network    = "m3-peer-routed"
		target6    = "2001:db8:fed1:13::2"
		targetPort = "9876"
		host4      = "10.253.12.1"
		peer4      = "10.253.12.2"
		host6      = "2001:db8:fed1:12::1"
		peer6      = "2001:db8:fed1:12::2"
	)

	g.check(0, "/sbin/kldload", "-n", "pf", "if_bridge", "if_epair")
	info, _ := g.check(0, "/sbin/pfctl", "-si")
	nat, _ := g.check(0, "/sbin/pfctl", "-sn")
	filter, _ := g.check(0, "/sbin/pfctl", "-sr")
	if !strings.Contains(info, "Status: Enabled") || !strings.Contains(nat, `nat-anchor "shert/*"`) ||
		!strings.Contains(filter, `anchor "shert/*"`) {
		t.Fatal("peer gate requires enabled pf and the Shert NAT and filter anchors")
	}
	for _, parameter := range []string{"net.inet.ip.forwarding", "net.inet6.ip6.forwarding"} {
		current, _ := g.check(0, "/sbin/sysctl", "-n", parameter)
		if strings.TrimSpace(current) != "1" {
			g.check(0, "/sbin/sysctl", parameter+"=1")
			t.Cleanup(func() { g.check(0, "/sbin/sysctl", parameter+"="+strings.TrimSpace(current)) })
		}
	}

	contextDir, peerRoot := t.TempDir(), t.TempDir()
	source := filepath.Join(contextDir, "peer.go")
	write(t, contextDir, "peer.go", peerFixture)
	binary := filepath.Join(contextDir, "peer-probe")
	g.check(0, "/usr/bin/env", "CGO_ENABLED=0", "go", "build", "-o", binary, source)
	probe, err := os.ReadFile(binary)
	must(t, err)
	must(t, os.WriteFile(filepath.Join(peerRoot, "peer-probe"), probe, 0755))
	write(t, contextDir, "Shertfile", "FROM "+baseRef+"\nCOPY peer-probe /peer-probe\n")
	g.shert(0, "build", "-t", "m3-peer-payload", contextDir)

	device, _ := g.check(0, "/sbin/ifconfig", "epair", "create")
	hostInterface := strings.TrimSpace(device)
	if hostInterface == "" || !strings.HasSuffix(hostInterface, "a") {
		t.Fatalf("unexpected epair interface %q", hostInterface)
	}
	t.Cleanup(func() { g.check(0, "/sbin/ifconfig", hostInterface, "destroy") })
	peerInterface := strings.TrimSuffix(hostInterface, "a") + "b"
	g.check(0, "/sbin/ifconfig", hostInterface, "inet", host4+"/30", "up")
	g.check(0, "/sbin/ifconfig", hostInterface, "inet6", host6+"/64", "-ifdisabled")
	peer := fmt.Sprintf("m3-peer-%d", os.Getpid())
	g.check(0, "/usr/sbin/jail", "-c", "name="+peer, "path="+peerRoot, "persist", "vnet", "vnet.interface="+peerInterface)
	t.Cleanup(func() { g.check(0, "/usr/sbin/jail", "-r", peer) })
	g.check(0, "/sbin/ifconfig", "-j", peer, "lo0", "up")
	g.check(0, "/sbin/ifconfig", "-j", peer, peerInterface, "inet", peer4+"/30", "up")
	g.check(0, "/sbin/ifconfig", "-j", peer, peerInterface, "inet6", peer6+"/64", "-ifdisabled")
	waitForPeerIPv6(g, peer, peerInterface, peer6)
	g.check(0, "/sbin/route", "-j", peer, "add", "-inet6", "2001:db8:fed1:13::/64", host6)

	g.shert(0, "network", "create", "--subnet", "10.253.13.0/29", "--ipv6-subnet", "2001:db8:fed1:13::/64", network)
	t.Cleanup(func() { g.shert(0, "network", "rm", network) })
	port := strconv.Itoa(freeTCPPort(t))
	run := []string{"run", "-d", "--name", targetName, "--network", network}
	for _, transport := range []string{"tcp", "udp"} {
		for _, address := range []string{host4, "[" + host6 + "]"} {
			run = append(run, "-p", address+":"+port+":"+targetPort+"/"+transport)
		}
	}
	g.shert(0, append(run, "m3-peer-payload", "/peer-probe", "serve", targetPort)...)
	t.Cleanup(func() {
		g.shert(0, "stop", targetName)
		g.shert(0, "rm", targetName)
	})

	for _, test := range []struct {
		protocol string
		host, ip string
	}{
		{"tcp4", host4, peer4}, {"udp4", host4, peer4},
		{"tcp6", host6, peer6}, {"udp6", host6, peer6},
	} {
		result, _ := g.check(0, "/usr/sbin/jexec", peer, "/peer-probe", "connect",
			test.protocol, net.JoinHostPort(test.host, port))
		if actual := strings.TrimSpace(result); actual != test.ip {
			t.Errorf("%s: server saw %q, want original peer %s", test.protocol, actual, test.ip)
		}
	}
	g.logf("peer checked original IPv4 and IPv6 source addresses over TCP and UDP")

	g.check(failure, "/usr/sbin/jexec", peer, "/peer-probe", "connect", "tcp6", net.JoinHostPort(target6, targetPort))

	// The same fixture on the router-side peer observes the unmodified source
	// address on a connection initiated by the Shert jail.
	ctx, cancel := context.WithCancel(context.Background())
	server := exec.CommandContext(ctx, "/usr/sbin/jexec", peer, "/peer-probe", "serve", targetPort)
	server.Stdout, server.Stderr = g.evidence, g.evidence
	must(t, server.Start())
	t.Cleanup(func() {
		cancel()
		_ = server.Wait()
	})
	result, _ := g.shert(0, "exec", targetName, "/peer-probe", "connect", "tcp6", net.JoinHostPort(peer6, targetPort))
	if actual := strings.TrimSpace(result); actual != target6 {
		t.Errorf("routed IPv6 peer received source %q, want %s", actual, target6)
	}

	g.shert(0, "network", "create", "--subnet", "10.253.14.0/29", "m3-peer-isolated")
	t.Cleanup(func() { g.shert(0, "network", "rm", "m3-peer-isolated") })
	g.shert(failure, "run", "--rm", "--network", "m3-peer-isolated", "m3-peer-payload",
		"/peer-probe", "connect", "tcp4", net.JoinHostPort("10.253.13.2", targetPort))

	// Find this publish rule using its unique host endpoint. Losing that anchor
	// must never turn the local relay into an externally accessible fallback.
	anchors, _ := g.check(0, "/sbin/pfctl", "-a", "shert", "-s", "Anchors")
	var own string
	for _, name := range strings.Fields(anchors) {
		rules, _ := g.check(0, "/sbin/pfctl", "-a", name, "-sr")
		if strings.Contains(rules, host4) && strings.Contains(rules, "port = "+port) &&
			strings.Contains(rules, "rdr-to") {
			own = name
			break
		}
	}
	if own == "" || !strings.HasPrefix(own, "shert/") {
		t.Fatalf("could not find the published port anchor in %q", anchors)
	}
	g.check(0, "/sbin/pfctl", "-a", own, "-F", "rules")
	g.check(failure, "/usr/sbin/jexec", peer, "/peer-probe", "connect",
		"tcp4", net.JoinHostPort(host4, port))
	g.check(failure, "/usr/sbin/jexec", peer, "/peer-probe", "connect",
		"udp6", net.JoinHostPort(host6, port))
}

func waitForPeerIPv6(g gate, jail, iface, address string) {
	g.t.Helper()
	for deadline := time.Now().Add(10 * time.Second); ; time.Sleep(100 * time.Millisecond) {
		current, _ := g.check(0, "/sbin/ifconfig", "-j", jail, iface)
		for _, line := range strings.Split(current, "\n") {
			fields := strings.Fields(line)
			if len(fields) >= 2 && fields[0] == "inet6" && fields[1] == address &&
				!strings.Contains(line, "tentative") && !strings.Contains(line, "duplicated") {
				return
			}
		}
		if time.Now().After(deadline) {
			g.t.Fatalf("peer IPv6 address never became usable: %s", current)
		}
	}
}

const peerFixture = `package main

import (
	"fmt"
	"net"
	"os"
	"time"
)

func main() {
	if os.Args[1] == "connect" {
		for attempt := 0; attempt < 4; attempt++ {
			result, err := query(os.Args[2], os.Args[3])
			if err == nil {
				fmt.Println(result)
				return
			}
			fmt.Fprintln(os.Stderr, err)
			time.Sleep(100 * time.Millisecond)
		}
		os.Exit(1)
	}
	port := os.Args[2]
	for _, transport := range []string{"4", "6"} {
		address := "::"
		if transport == "4" {
			address = "0.0.0.0"
		}
		tcp, err := net.Listen("tcp"+transport, net.JoinHostPort(address, port))
		if err != nil {
			panic(err)
		}
		go acceptTCP(tcp)
		udp, err := net.ListenPacket("udp"+transport, net.JoinHostPort(address, port))
		if err != nil {
			panic(err)
		}
		go acceptUDP(udp)
	}
	select {}
}

func query(transport, address string) (string, error) {
	conn, err := net.DialTimeout(transport, address, 600*time.Millisecond)
	if err != nil {
		return "", err
	}
	defer conn.Close()
	if err := conn.SetDeadline(time.Now().Add(600 * time.Millisecond)); err != nil {
		return "", err
	}
	if _, err := conn.Write([]byte("source-ip")); err != nil {
		return "", err
	}
	var buffer [64]byte
	n, err := conn.Read(buffer[:])
	return string(buffer[:n]), err
}

func acceptTCP(listener net.Listener) {
	for {
		conn, err := listener.Accept()
		if err != nil {
			panic(err)
		}
		go func() {
			defer conn.Close()
			_ = conn.SetDeadline(time.Now().Add(time.Second))
			var buffer [64]byte
			if n, _ := conn.Read(buffer[:]); n != 0 {
				host, _, _ := net.SplitHostPort(conn.RemoteAddr().String())
				_, _ = fmt.Fprint(conn, host)
			}
		}()
	}
}

func acceptUDP(conn net.PacketConn) {
	var buffer [64]byte
	for {
		_, peer, err := conn.ReadFrom(buffer[:])
		if err != nil {
			panic(err)
		}
		host, _, _ := net.SplitHostPort(peer.String())
		_, _ = conn.WriteTo([]byte(host), peer)
	}
}
`
