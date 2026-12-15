package main

import (
	"bytes"
	"crypto/tls"
	"crypto/x509"
	"encoding/binary"
	"fmt"
	"github.com/quic-go/quic-go/http3"
	k "github.com/xtaci/kcp-go/v5"
	"golang.org/x/sys/unix"
	"io"
	"log"
	"math/rand"
	"net"
	"net/http"
	"os"
	"sort"
	"sync"
	"time"
)

var be = binary.BigEndian
var data = make([]byte, 256*1024)
var v4 = "10.77.0.2"
var v6 = "[fd77::2]"

func must(e error) {
	if e != nil {
		panic(e)
	}
}
func tune(c *k.UDPSession) { c.SetMtu(1200); c.SetNoDelay(1, 10, 2, 1); c.SetWindowSize(128, 128) }
func send(c net.Conn) {
	defer c.Close()
	c.SetDeadline(time.Now().Add(14 * time.Second))
	b := make([]byte, 1)
	if _, e := io.ReadFull(c, b); e != nil {
		return
	}
	if _, e := c.Write(data); e != nil {
		return
	}
	if _, e := io.ReadFull(c, b); e != nil {
		return
	}
	r := uint32(0)
	if t, ok := c.(*net.TCPConn); ok {
		raw, _ := t.SyscallConn()
		raw.Control(func(fd uintptr) {
			info, e := unix.GetsockoptTCPInfo(int(fd), unix.IPPROTO_TCP, unix.TCP_INFO)
			if e == nil {
				r = info.Total_retrans
			}
		})
	}
	binary.Write(c, be, r)
	c.Read(b)
}
func dns(i int) []byte {
	p := []byte{0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 4, 'l', 'a', 'b', '1', 4, 't', 'e', 's', 't', 0, 0, 1, 0, 1}
	be.PutUint16(p, uint16(i))
	return p
}
func answer(i int) []byte {
	p := dns(i)
	p[2] = 129
	p[3] = 128
	p[7] = 1
	return append(p, 192, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, 192, 0, 2, 1)
}
func echo(addr string, isdns bool) {
	c, e := net.ListenPacket("udp", addr)
	must(e)
	b := make([]byte, 1500)
	for {
		n, a, e := c.ReadFrom(b)
		must(e)
		if isdns {
			if n == len(dns(0)) {
				c.WriteTo(answer(int(be.Uint16(b))), a)
			}
		} else {
			c.WriteTo(b[:n], a)
		}
	}
}
func server() {
	go echo(v4+":53", true)
	go echo(v6+":8001", false)
	h := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { w.Write(data) })
	go func() { log.Fatal(http.ListenAndServeTLS(v4+":8443", "/cert", "/key", h)) }()
	go func() { log.Fatal(http3.ListenAndServeTLS(v6+":8444", "/cert", "/key", h)) }()
	go func() {
		l, e := k.ListenWithOptions(v4+":8003", nil, 0, 0)
		must(e)
		for {
			c, e := l.AcceptKCP()
			must(e)
			tune(c)
			go send(c)
		}
	}()
	l, e := net.Listen("tcp", v4+":8002")
	must(e)
	for {
		c, e := l.Accept()
		must(e)
		go send(c)
	}
}
func transfer(kind string) (int, error) {
	var c net.Conn
	var e error
	if kind == "tcp" {
		c, e = net.DialTimeout("tcp", v4+":8002", 6*time.Second)
	} else if kind == "kcp" {
		var u *k.UDPSession
		u, e = k.DialWithOptions(v4+":8003", nil, 0, 0)
		if e == nil {
			tune(u)
			c = u
		}
	} else {
		cert, _ := os.ReadFile("/cert")
		roots := x509.NewCertPool()
		roots.AppendCertsFromPEM(cert)
		cfg := &tls.Config{RootCAs: roots}
		client := http.Client{Timeout: 14 * time.Second}
		url := "https://" + v4 + ":8443/"
		if kind == "h3" {
			tr := &http3.Transport{TLSClientConfig: cfg}
			defer tr.Close()
			client.Transport = tr
			url = "https://" + v6 + ":8444/"
		} else {
			client.Transport = &http.Transport{TLSClientConfig: cfg, DisableKeepAlives: true}
		}
		resp, e := client.Get(url)
		if e != nil {
			return 0, e
		}
		defer resp.Body.Close()
		b, e := io.ReadAll(resp.Body)
		if e != nil {
			return 0, e
		}
		if !bytes.Equal(b, data) || kind == "h3" && resp.ProtoMajor != 3 {
			return 0, fmt.Errorf("protocol/data mismatch")
		}
		return 0, nil
	}
	if e != nil {
		return 0, e
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(14 * time.Second))
	c.Write([]byte{1})
	b := make([]byte, len(data))
	if _, e = io.ReadFull(c, b); e != nil {
		return 0, e
	}
	if !bytes.Equal(b, data) {
		return 0, fmt.Errorf("corrupt")
	}
	c.Write([]byte{1})
	var r uint32
	e = binary.Read(c, be, &r)
	c.Write([]byte{1})
	return int(r), e
}
func bulk(label, kind string) {
	t := time.Now()
	r, e := transfer(kind)
	dt := time.Since(t).Seconds()
	fmt.Printf("BULK %s %s %.3f %.3f %d %v\n", label, kind, dt, 2.097152/dt, r, e)
}
func small(label string, d bool) {
	addr := v6 + ":8001"
	name := "game"
	n := 300
	interval := 10 * time.Millisecond
	limit := 50.
	if d {
		addr = v4 + ":53"
		name = "dns"
		n = 600
		interval = 5 * time.Millisecond
		limit = 100
	}
	c, e := net.Dial("udp", addr)
	must(e)
	defer c.Close()
	t0 := time.Now()
	sent := make([]int64, n)
	var mu sync.Mutex
	done := make(chan bool)
	go func() {
		defer close(done)
		b := make([]byte, 1500)
		seen := make([]bool, n)
		late := 0
		var v []float64
		for len(v) < n {
			sz, e := c.Read(b)
			if e != nil {
				break
			}
			now := time.Since(t0).Nanoseconds()
			if sz < 2 {
				continue
			}
			i := int(be.Uint16(b))
			if i >= n || seen[i] || d && !bytes.Equal(b[:sz], answer(i)) || !d && (sz != 96 || !bytes.Equal(b[2:sz], data[i:i+94])) {
				continue
			}
			seen[i] = true
			mu.Lock()
			dt := float64(now-sent[i]) / 1e6
			mu.Unlock()
			v = append(v, dt)
			if dt > limit {
				late++
			}
		}
		sort.Float64s(v)
		p := func(q int) float64 {
			if len(v) == 0 {
				return -1
			}
			return v[(len(v)*q+99)/100-1]
		}
		fmt.Printf("SMALL %s %s %d %d %d %.2f %.2f %.2f\n", label, name, n, len(v), late, p(50), p(95), p(99))
	}()
	for i := 0; i < n; i++ {
		time.Sleep(time.Until(t0.Add(time.Duration(i) * interval)))
		b := dns(i)
		if !d {
			b = append(b[:2:2], data[i:i+94]...)
		}
		mu.Lock()
		sent[i] = time.Since(t0).Nanoseconds()
		mu.Unlock()
		_, e = c.Write(b)
		must(e)
	}
	c.SetReadDeadline(time.Now().Add(time.Second))
	<-done
}
func main() {
	rand.New(rand.NewSource(1)).Read(data)
	switch os.Args[1] {
	case "server":
		server()
	case "small":
		small("solo", false)
		small("solo", true)
	case "bulk":
		for _, x := range []string{"tcp", "https", "h3", "kcp"} {
			bulk("solo", x)
		}
	case "mix":
		var w sync.WaitGroup
		w.Add(6)
		for _, d := range []bool{true, false} {
			go func() { defer w.Done(); small("mix", d) }()
		}
		for _, x := range []string{"tcp", "https", "h3", "kcp"} {
			go func() { defer w.Done(); bulk("mix", x) }()
		}
		w.Wait()
	}
}
