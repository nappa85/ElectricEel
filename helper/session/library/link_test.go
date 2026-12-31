package library

import (
	"context"
	"errors"
	"sync"
	"testing"
	"time"

	"github.com/teslamotors/vehicle-command/pkg/connector"
	"github.com/teslamotors/vehicle-command/pkg/connector/inet"
	"github.com/teslamotors/vehicle-command/pkg/protocol"
	universal "github.com/teslamotors/vehicle-command/pkg/protocol/protobuf/universalmessage"
	"google.golang.org/protobuf/proto"
)

// fakeLink plays Rust and the vehicle: each message is written at once, and
// answered with a RoutableMessage carrying fault.
type fakeLink struct {
	backend *Tesla
	link    uint64
	fault   universal.MessageFault_E
	// answer overrides how a send ends; silent leaves it unanswered.
	answer SendResult
	silent bool

	mu       sync.Mutex
	messages [][]byte
	closed   bool
	unusable bool
}

func (f *fakeLink) LinkSend(link, id uint64, message []byte) {
	f.mu.Lock()
	f.messages = append(f.messages, append([]byte(nil), message...))
	f.mu.Unlock()
	if f.silent {
		return
	}
	go func() {
		f.backend.LinkSent(link, id, f.answer, "write failed")
		if f.answer != Sent {
			return
		}
		var request universal.RoutableMessage
		if proto.Unmarshal(message, &request) != nil {
			return
		}
		reply, err := proto.Marshal(&universal.RoutableMessage{
			FromDestination: &universal.Destination{SubDestination: &universal.Destination_Domain{Domain: request.GetToDestination().GetDomain()}},
			ToDestination:   &universal.Destination{SubDestination: &universal.Destination_RoutingAddress{RoutingAddress: request.GetFromDestination().GetRoutingAddress()}},
			RequestUuid:     request.GetUuid(),
			SignedMessageStatus: &universal.MessageStatus{
				OperationStatus:    universal.OperationStatus_E_OPERATIONSTATUS_ERROR,
				SignedMessageFault: f.fault,
			},
		})
		if err == nil {
			f.backend.LinkReceived(link, reply)
		}
	}()
}

func (f *fakeLink) LinkClose(_ uint64, unusable bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.closed, f.unusable = true, unusable
}

func (f *fakeLink) closeRequest() (unusable, closed bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.unusable, f.closed
}

// connectedTesla has an unauthenticated vehicle session on a fake link.
func connectedTesla(t *testing.T) (*Tesla, *fakeLink) {
	t.Helper()
	scalar := make([]byte, 32)
	scalar[31] = 1
	backend, err := NewTesla("5YJ3E1EA7KF000001", scalar)
	if err != nil {
		t.Fatal(err)
	}
	fake := &fakeLink{backend: backend, link: 7}
	backend.Bind(context.Background(), nil, nil, fake)
	backend.LinkOpen(fake.link)
	if result := backend.Execute(context.Background(), Request{Operation: Connect}); result.Status != OK {
		t.Fatalf("connect: %+v", result)
	}
	return backend, fake
}

func TestConnectNeedsALink(t *testing.T) {
	backend, fake := connectedTesla(t)
	if result := backend.Execute(context.Background(), Request{Operation: Disconnect}); result.Status != OK {
		t.Fatal(result)
	}
	if unusable, closed := fake.closeRequest(); !closed || unusable {
		t.Fatalf("closed=%v unusable=%v after Disconnect, want a plain close", closed, unusable)
	}
	// The same link cannot be used again.
	if result := backend.Execute(context.Background(), Request{Operation: Connect}); result.Status != NotConnected {
		t.Fatalf("connect without a link = %+v", result)
	}
}

func TestLinkSendReportsHowTheWriteEnded(t *testing.T) {
	for _, test := range []struct {
		name      string
		answer    SendResult
		silent    bool
		uncertain bool
		retired   bool
	}{
		{name: "sent", answer: Sent},
		{name: "not sent", answer: NotSent},
		{name: "maybe sent", answer: MaybeSent, uncertain: true, retired: true},
		{name: "deadline", silent: true, uncertain: true, retired: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			backend, fake := connectedTesla(t)
			fake.answer, fake.silent = test.answer, test.silent
			ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
			defer cancel()
			err := backend.conn.Send(ctx, []byte{1, 2, 3})
			if (err == nil) != (test.name == "sent") {
				t.Fatalf("Send = %v", err)
			}
			if got := protocol.MayHaveSucceeded(err); got != test.uncertain {
				t.Fatalf("MayHaveSucceeded(%v) = %v", err, got)
			}
			if test.uncertain && classify(err).Status != Uncertain {
				t.Fatalf("status %d, want Uncertain", classify(err).Status)
			}
			unusable, closed := fake.closeRequest()
			if closed != test.retired || unusable != test.retired {
				t.Fatalf("closed=%v unusable=%v, want %v", closed, unusable, test.retired)
			}
			if test.retired {
				// Nothing follows a message that may be half written.
				err := backend.conn.Send(context.Background(), []byte{4})
				if !errors.Is(err, protocol.ErrNotConnected) || protocol.MayHaveSucceeded(err) {
					t.Fatalf("Send on a retired link = %v", err)
				}
			}
		})
	}
}

func TestLinkDropDuringASendIsUncertain(t *testing.T) {
	backend, fake := connectedTesla(t)
	fake.silent = true
	go func() {
		time.Sleep(20 * time.Millisecond)
		backend.LinkDown(fake.link)
	}()
	err := backend.conn.Send(context.Background(), []byte{1})
	if !protocol.MayHaveSucceeded(err) {
		t.Fatalf("Send = %v, want an uncertain failure", err)
	}
	if _, closed := fake.closeRequest(); closed {
		t.Fatal("asked Rust to close a link it reported gone")
	}
}

func TestLateSendAnswerIsNotTakenForTheNextSend(t *testing.T) {
	link := newLink(1, "", noLinks{})
	link.sent(1, sendReply{result: MaybeSent}) // nobody waits for it
	link.lastSend = 1
	go func() {
		for !link.isDown() {
			link.sent(2, sendReply{result: Sent})
			time.Sleep(time.Millisecond)
		}
	}()
	defer link.Close()
	if err := link.Send(context.Background(), []byte{1}); err != nil {
		t.Fatal(err)
	}
}

func TestFullInboxRetiresTheLink(t *testing.T) {
	backend, fake := connectedTesla(t)
	link := newLink(9, "", fake)
	for i := 0; i <= cap(link.inbox); i++ {
		link.received([]byte{byte(i)})
	}
	if unusable, closed := fake.closeRequest(); !closed || !unusable {
		t.Fatal("a lost response left the link in use")
	}
	_ = backend
}

func TestTapSeesMessagesWithoutTakingThem(t *testing.T) {
	link := newLink(1, "", noLinks{})
	link.setTap(func(message []byte) { message[0] = 0 })
	link.received([]byte{5, 6})
	if got := <-link.Receive(); got[0] != 5 {
		t.Fatalf("the tap changed the message: %v", got)
	}
	link.setTap(nil)
	link.received([]byte{7})
	if got := <-link.Receive(); got[0] != 7 {
		t.Fatalf("got %v", got)
	}
}

func TestMessagesOfAnotherLinkAreIgnored(t *testing.T) {
	backend, fake := connectedTesla(t)
	backend.LinkReceived(fake.link+1, []byte{1})
	backend.LinkSent(fake.link+1, 1, MaybeSent, "")
	backend.LinkDown(fake.link + 1)
	if backend.conn.isDown() || len(backend.conn.inbox) != 0 {
		t.Fatal("another link's event reached this one")
	}
}

func TestAnInternetLinkAuthenticatesAsVehicleCommandsInternetConnector(t *testing.T) {
	ble := newLink(1, "VIN", nil)
	internet := newLink(InternetLink|1, "VIN", nil)
	if ble.PreferredAuthMethod() != connector.AuthMethodGCM || ble.AllowedLatency() != 4*time.Second {
		t.Fatalf("a Bluetooth link changed: %v %v", ble.PreferredAuthMethod(), ble.AllowedLatency())
	}
	if internet.PreferredAuthMethod() != connector.AuthMethodHMAC || internet.AllowedLatency() != inet.MaxLatency {
		t.Fatalf("an internet link: %v %v", internet.PreferredAuthMethod(), internet.AllowedLatency())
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
