package library

import (
	"context"
	"sync/atomic"
	"testing"
	"time"
)

// DRIVE AuthenticationRequest as a bare FromVCSECMessage (see
// internal/phoneprotocol/auth_test.go for the wire layout).
var driveRequest = []byte{0x1a, 0x0a, 0x12, 0x06, 0x0a, 0x04, 0x00, 0x01, 0x0f, 0x2c, 0x18, 0x02}

// The RX-loop tap must not queue ordinary command responses (they used to
// fill the inbox and fault the session as an "auth failure"), must keep only
// the newest request, and must never block GATT reassembly.
func TestAuthTapQueuesOnlyTheNewestRealRequest(t *testing.T) {
	var passive atomic.Bool
	passive.Store(true)
	requests := make(chan int, 1)
	var logged int
	tap := authTap(context.Background(), &passive, requests, func(string, ...interface{}) { logged++ })

	for i := 0; i < 100; i++ {
		tap([]byte{0x0a, 0x00}) // not an AuthenticationRequest
	}
	if len(requests) != 0 {
		t.Fatal("ordinary inbound datagram queued as an authentication request")
	}
	done := make(chan struct{})
	go func() {
		tap(driveRequest)
		tap(driveRequest) // must replace, not block
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(time.Second):
		t.Fatal("tap blocked the RX loop on a full queue")
	}
	if len(requests) != 1 || logged != 1 {
		t.Fatalf("queued=%d replaced-logs=%d, want 1/1", len(requests), logged)
	}
	passive.Store(false)
	<-requests
	tap(driveRequest)
	if len(requests) != 0 {
		t.Fatal("request queued while passive entry is disabled")
	}
}

// A command on a link that dropped reports NotConnected and releases the
// vehicle session; only Rust makes new links.
func TestCommandOnDroppedLinkReportsNotConnected(t *testing.T) {
	backend, vehicle := connectedTesla(t)
	backend.LinkDown(vehicle.link)
	honk := Request{ID: 1, Operation: VehicleCommand, Command: commandID(t, "honk")}
	result := backend.Execute(context.Background(), honk)
	if result.Status != NotConnected {
		t.Fatalf("status %d (%s), want NotConnected", result.Status, result.Error)
	}
	if backend.car != nil {
		t.Fatal("dropped link was reused")
	}
	if _, closed := vehicle.closeRequest(); closed {
		t.Fatal("asked Rust to close a link it reported gone")
	}
}

func commandID(t *testing.T, name string) uint32 {
	t.Helper()
	for i, candidate := range commandNames {
		if candidate == name {
			return uint32(i + 1)
		}
	}
	t.Fatalf("unknown command %s", name)
	return 0
}

// The vehicle asks for authentication as soon as the link is up, while
// connect's session handshake still runs. The request waits for the session
// (it used to fail with ErrNoSession), and the newest one by then is answered.
func TestAuthenticationWaitsForTheSessionAndAnswersTheNewest(t *testing.T) {
	ready, down := make(chan struct{}), make(chan struct{})
	requests := make(chan int, 1)
	answered := make(chan [2]int, 1)
	go func() {
		level, ok := awaitSession(context.Background(), down, ready, requests, 1)
		ok2 := 0
		if ok {
			ok2 = 1
		}
		answered <- [2]int{level, ok2}
	}()
	select {
	case got := <-answered:
		t.Fatalf("answered before the session existed: %v", got)
	case <-time.After(50 * time.Millisecond):
	}
	requests <- 2 // The vehicle asked again meanwhile.
	tesla := &Tesla{vcsec: ready}
	tesla.sessionReady()
	tesla.sessionReady() // Once more, as another authenticate on the link does.
	select {
	case got := <-answered:
		if got != [2]int{2, 1} {
			t.Fatalf("answered %v, want the newest request (2)", got)
		}
	case <-time.After(time.Second):
		t.Fatal("not answered once the session existed")
	}
	// Later requests on the same link are answered at once.
	if level, ok := awaitSession(context.Background(), down, ready, requests, 1); !ok || level != 1 {
		t.Fatalf("got %d %v", level, ok)
	}
}

// A link that ends, or a responder stopped, before the session exists
// answers nothing.
func TestAuthenticationWaitEndsWithTheLink(t *testing.T) {
	ready, down := make(chan struct{}), make(chan struct{})
	close(down)
	if _, ok := awaitSession(context.Background(), down, ready, make(chan int, 1), 1); ok {
		t.Fatal("answered on a link that ended")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, ok := awaitSession(ctx, make(chan struct{}), ready, make(chan int, 1), 1); ok {
		t.Fatal("answered after the responder stopped")
	}
	// No session channel (none started yet): nothing to mark.
	(&Tesla{}).sessionReady()
}
