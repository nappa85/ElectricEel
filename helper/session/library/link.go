package library

import (
	"context"
	"errors"
	"sync"
	"time"

	"github.com/teslamotors/vehicle-command/pkg/connector"
	"github.com/teslamotors/vehicle-command/pkg/protocol"
)

// SendResult says how Rust's write of one message ended.
type SendResult uint32

const (
	Sent SendResult = iota
	// NotSent: the vehicle cannot have received the message.
	NotSent
	// MaybeSent: the vehicle may have received it.
	MaybeSent
)

// LinkSink carries a link's requests to Rust, which owns the radio. Both are
// answered or acted on later, from another thread.
type LinkSink interface {
	// LinkSend asks to send message; LinkSent answers with the same id.
	LinkSend(link, id uint64, message []byte)
	// LinkClose ends the link: unusable if its stream can no longer be
	// trusted, otherwise because the library is done with it.
	LinkClose(link uint64, unusable bool)
}

type sendReply struct {
	result SendResult
	detail string
}

// link is vehicle-command's connector.Connector over the GATT link Rust
// keeps. Messages cross whole: Rust frames them and splits them into blocks.
type link struct {
	id   uint64
	vin  string
	sink LinkSink

	// sendMu serializes Send; it also guards lastSend.
	sendMu   sync.Mutex
	lastSend uint64
	replies  chan linkReply

	inbox chan []byte
	// tap sees every inbound message before the dispatcher does, and must
	// not block. vehicle-command drops the vehicle's unsolicited
	// authentication requests, which passive entry answers.
	tapMu sync.Mutex
	tap   func([]byte)

	// down is closed once the link cannot be used any more.
	down     chan struct{}
	downOnce sync.Once
	// closeOnce makes Rust hear about the end of the link at most once.
	closeOnce sync.Once
}

// InternetLink marks a link id Rust serves over Tesla's Fleet API rather
// than Bluetooth: Rust carries each message to the signed_command endpoint
// and back. Such a link authenticates as vehicle-command's own internet
// connector does (pkg/connector/inet): HMAC, and a server's latency.
const InternetLink uint64 = 1 << 63

// internetLatency is inet.MaxLatency.
const internetLatency = 10 * time.Second

type linkReply struct {
	id uint64
	sendReply
}

var _ connector.Connector = (*link)(nil)

func newLink(id uint64, vin string, sink LinkSink) *link {
	return &link{
		id: id, vin: vin, sink: sink,
		replies: make(chan linkReply, 1),
		inbox:   make(chan []byte, connector.BufferSize),
		down:    make(chan struct{}),
	}
}

func (l *link) Receive() <-chan []byte { return l.inbox }
func (l *link) VIN() string            { return l.vin }
func (l *link) internet() bool         { return l.id&InternetLink != 0 }

func (l *link) PreferredAuthMethod() connector.AuthMethod {
	if l.internet() {
		return connector.AuthMethodHMAC
	}
	return connector.AuthMethodGCM
}

func (l *link) RetryInterval() time.Duration { return time.Second }

func (l *link) AllowedLatency() time.Duration {
	if l.internet() {
		return internetLatency
	}
	return 4 * time.Second
}

func (l *link) markDown() { l.downOnce.Do(func() { close(l.down) }) }

func (l *link) isDown() bool {
	select {
	case <-l.down:
		return true
	default:
		return false
	}
}

func (l *link) end(unusable bool) {
	l.closeOnce.Do(func() {
		lost := l.isDown()
		l.markDown()
		if !lost { // Rust ended it otherwise.
			l.sink.LinkClose(l.id, unusable)
		}
	})
}

// Close releases the link; Rust disconnects it.
func (l *link) Close() { l.end(false) }

// Send passes buffer to Rust and waits until it is written. A message whose
// fate is unknown retires the link: the stream may hold part of it, and the
// vehicle may have acted on it.
func (l *link) Send(ctx context.Context, buffer []byte) error {
	l.sendMu.Lock()
	defer l.sendMu.Unlock()
	if l.isDown() {
		return protocol.ErrNotConnected
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	l.lastSend++
	l.sink.LinkSend(l.id, l.lastSend, buffer)
	for {
		select {
		case reply := <-l.replies:
			if reply.id != l.lastSend {
				continue
			}
			switch reply.result {
			case Sent:
				return nil
			case NotSent:
				return errors.New(reply.detail)
			default:
				return l.uncertain(errors.New(reply.detail))
			}
		case <-ctx.Done():
			return l.uncertain(ctx.Err())
		case <-l.down:
			return l.uncertain(errors.New("link dropped"))
		}
	}
}

func (l *link) uncertain(err error) error {
	l.end(true)
	return &protocol.CommandError{
		Err:               errors.Join(protocol.ErrNotConnected, err),
		PossibleSuccess:   true,
		PossibleTemporary: false,
	}
}

func (l *link) sent(id uint64, reply sendReply) {
	select {
	case l.replies <- linkReply{id, reply}:
	default: // Nobody waits for it any more.
	}
}

func (l *link) setTap(tap func([]byte)) {
	l.tapMu.Lock()
	l.tap = tap
	l.tapMu.Unlock()
}

// received delivers one message. Called in order, from one thread.
func (l *link) received(message []byte) {
	l.tapMu.Lock()
	tap := l.tap
	l.tapMu.Unlock()
	if tap != nil {
		tap(append([]byte(nil), message...))
	}
	select {
	case l.inbox <- message:
	default:
		// Losing a response would leave commands ambiguous.
		l.end(true)
	}
}

// LinkOpen offers a new link for the next Connect.
func (t *Tesla) LinkOpen(id uint64) {
	t.linkMu.Lock()
	defer t.linkMu.Unlock()
	t.link = newLink(id, t.vin, t.links)
}

func (t *Tesla) linkByID(id uint64) *link {
	t.linkMu.Lock()
	defer t.linkMu.Unlock()
	if t.link == nil || t.link.id != id {
		return nil
	}
	return t.link
}

func (t *Tesla) LinkReceived(id uint64, message []byte) {
	if link := t.linkByID(id); link != nil {
		link.received(message)
	}
}

func (t *Tesla) LinkSent(id, send uint64, result SendResult, detail string) {
	if link := t.linkByID(id); link != nil {
		link.sent(send, sendReply{result, detail})
	}
}

// LinkDown says that the link is gone.
func (t *Tesla) LinkDown(id uint64) {
	if link := t.linkByID(id); link != nil {
		link.markDown()
	}
}

// takeLink returns the current link if it is up.
func (t *Tesla) takeLink() *link {
	t.linkMu.Lock()
	defer t.linkMu.Unlock()
	if t.link == nil || t.link.isDown() {
		return nil
	}
	return t.link
}
