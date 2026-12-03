package server

import (
	"bufio"
	"net"
	"sync"
	"time"
)

// Split shares one port between HTTPS and plain HTTP: a connection whose
// first byte starts a TLS handshake (0x16) goes to tlsLn, any other to
// plainLn. So http://<module>:7280 still opens the certificate page (and
// the copy on a computer can keep talking plain HTTP), while
// https://<module>:7280 is the secure page Safari wants.
func Split(ln net.Listener) (tlsLn, plainLn net.Listener) {
	t := &chanListener{ln: ln, conns: make(chan net.Conn), done: make(chan struct{})}
	p := &chanListener{ln: ln, conns: make(chan net.Conn), done: t.done, once: &t.closeOnce}
	t.once = &t.closeOnce
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				t.close()
				return
			}
			go func() {
				c.SetReadDeadline(time.Now().Add(10 * time.Second))
				br := bufio.NewReader(c)
				first, err := br.Peek(1)
				if err != nil {
					c.Close()
					return
				}
				c.SetReadDeadline(time.Time{})
				pc := &peekedConn{Conn: c, r: br}
				target := p
				if first[0] == 0x16 {
					target = t
				}
				select {
				case target.conns <- pc:
				case <-t.done:
					c.Close()
				}
			}()
		}
	}()
	return t, p
}

type peekedConn struct {
	net.Conn
	r *bufio.Reader
}

func (c *peekedConn) Read(b []byte) (int, error) { return c.r.Read(b) }

type chanListener struct {
	ln        net.Listener
	conns     chan net.Conn
	done      chan struct{}
	once      *sync.Once
	closeOnce sync.Once
}

func (l *chanListener) Accept() (net.Conn, error) {
	select {
	case c := <-l.conns:
		return c, nil
	case <-l.done:
		return nil, net.ErrClosed
	}
}

func (l *chanListener) close() {
	l.once.Do(func() {
		close(l.done)
		l.ln.Close()
	})
}

func (l *chanListener) Close() error { l.close(); return nil }

func (l *chanListener) Addr() net.Addr { return l.ln.Addr() }
