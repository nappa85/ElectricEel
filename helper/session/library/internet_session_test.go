package library

import (
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/teslamotors/vehicle-command/pkg/cache"
	"github.com/teslamotors/vehicle-command/pkg/protocol"
	"github.com/teslamotors/vehicle-command/pkg/protocol/protobuf/signatures"
	universal "github.com/teslamotors/vehicle-command/pkg/protocol/protobuf/universalmessage"
	"google.golang.org/protobuf/proto"
)

// cachedVCSEC is a cache holding a VCSEC session with a made-up car, as
// vehicle-command's tools save one.
func cachedVCSEC(t *testing.T, vin string) *cache.SessionCache {
	t.Helper()
	car, err := ecdh.P256().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	info, err := proto.Marshal(&signatures.SessionInfo{
		Counter:   5,
		PublicKey: car.PublicKey().Bytes(),
		Epoch:     make([]byte, 16),
		ClockTime: 100,
	})
	if err != nil {
		t.Fatal(err)
	}
	saved, err := json.Marshal(map[string]any{"vehicles": map[string]any{vin: []map[string]any{{
		"created_at": time.Now(),
		"domain":     int(universal.Domain_DOMAIN_VEHICLE_SECURITY),
		"data":       info,
	}}}})
	if err != nil {
		t.Fatal(err)
	}
	sessions, err := cache.Import(strings.NewReader(string(saved)))
	if err != nil {
		t.Fatal(err)
	}
	return sessions
}

func silentTesla(t *testing.T, link uint64) (*Tesla, *fakeLink) {
	t.Helper()
	scalar := make([]byte, 32)
	scalar[31] = 1
	backend, err := NewTesla("5YJ3E1EA7KF000001", scalar)
	if err != nil {
		t.Fatal(err)
	}
	fake := &fakeLink{backend: backend, link: link, silent: true}
	backend.Bind(context.Background(), nil, nil, fake)
	return backend, fake
}

func connectVCSEC(backend *Tesla, link uint64) Result {
	backend.LinkOpen(link)
	ctx, cancel := context.WithTimeout(context.Background(), 300*time.Millisecond)
	defer cancel()
	return backend.Execute(ctx, Request{Operation: Connect, Domain: 1})
}

func TestAnInternetLinkReusesTheCarsSessionWithoutAHandshake(t *testing.T) {
	backend, fake := silentTesla(t, InternetLink|1)
	backend.internetSessions = cachedVCSEC(t, backend.vin)
	if result := connectVCSEC(backend, fake.link); result.Status != OK {
		t.Fatalf("connect: %+v", result)
	}
	if len(fake.messages) != 0 {
		t.Fatalf("sent %d messages: a handshake despite the cached session", len(fake.messages))
	}
	backend.Execute(context.Background(), Request{Operation: Disconnect})
	if _, ok := backend.internetSessions.GetEntry(backend.vin); !ok {
		t.Fatal("the session was not kept for the next internet link")
	}
}

func TestTheKeptSessionsTimesAreWallClockOnly(t *testing.T) {
	// Go's monotonic clock stops while the phone sleeps: a time kept with
	// it would date the next link's messages behind the car's clock by the
	// time asleep, and the car refuse them as expired.
	backend, fake := silentTesla(t, InternetLink|1)
	backend.internetSessions = cachedVCSEC(t, backend.vin)
	if result := connectVCSEC(backend, fake.link); result.Status != OK {
		t.Fatalf("connect: %+v", result)
	}
	backend.Execute(context.Background(), Request{Operation: Disconnect})
	entries, ok := backend.internetSessions.GetEntry(backend.vin)
	if !ok || len(entries) == 0 {
		t.Fatal("the session was not kept for the next internet link")
	}
	for _, entry := range entries {
		if strings.Contains(entry.CreatedAt.String(), "m=") {
			t.Fatalf("kept with the monotonic clock: %v", entry.CreatedAt)
		}
	}
}

func TestASessionTheCarDoesNotAnswerIsNotKept(t *testing.T) {
	// Kept, a session the car keeps refusing would be saved again at each
	// disconnect: every command would fail, each message billed.
	backend, fake := silentTesla(t, InternetLink|1)
	backend.internetSessions = cachedVCSEC(t, backend.vin)
	if result := connectVCSEC(backend, fake.link); result.Status != OK {
		t.Fatalf("connect: %+v", result)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 300*time.Millisecond)
	defer cancel()
	if result := backend.Execute(ctx, Request{Operation: BodyControllerState}); result.Status == OK {
		t.Fatalf("the silent car answered: %+v", result)
	}
	backend.Execute(context.Background(), Request{Operation: Disconnect})
	if _, ok := backend.internetSessions.GetEntry(backend.vin); ok {
		t.Fatal("the refused session was kept for the next link")
	}
}

func TestABluetoothLinkDoesNotUseTheInternetSessions(t *testing.T) {
	backend, fake := silentTesla(t, 7)
	backend.internetSessions = cachedVCSEC(t, backend.vin)
	if result := connectVCSEC(backend, fake.link); result.Status == OK {
		t.Fatal("connected without the car's answer")
	}
	if len(fake.messages) == 0 {
		t.Fatal("no handshake over Bluetooth")
	}
}

func TestAnUnreadableCacheCostsOnlyTheHandshake(t *testing.T) {
	backend, fake := silentTesla(t, InternetLink|1)
	sessions, err := cache.Import(strings.NewReader(`{"vehicles":{"5YJ3E1EA7KF000001":[{"domain":2,"data":"AQID"}]}}`))
	if err != nil {
		t.Fatal(err)
	}
	backend.internetSessions = sessions
	if result := connectVCSEC(backend, fake.link); result.Status == OK {
		t.Fatal("connected without the car's answer")
	}
	if len(fake.messages) == 0 {
		t.Fatal("no handshake after dropping the unreadable cache")
	}
}

func TestACommandTheCarDeclinesKeepsTheSession(t *testing.T) {
	// The car authenticated the command and declined it (a NominalError:
	// the charge port already open, say): the session is good. Dropped,
	// the next command through Tesla paid another, billed, handshake.
	declined := classify(fmt.Errorf("charge port: %w", &protocol.NominalError{Details: errors.New("already open")}))
	if declined.Status == OK || !declined.declined {
		t.Fatalf("not read as declined: %+v", declined)
	}
	if dropsInternetSessions(declined) {
		t.Fatal("a session the car answered with was dropped")
	}
	for _, failed := range []Result{
		{Status: Failed, Error: "no answer"},
		{Status: TimedOut},
		{Status: Uncertain},
	} {
		if !dropsInternetSessions(failed) {
			t.Fatalf("kept after %+v", failed)
		}
	}
	for _, kept := range []Result{{Status: OK}, {Status: Cancelled}} {
		if dropsInternetSessions(kept) {
			t.Fatalf("dropped after %+v", kept)
		}
	}
}
