package library

import (
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"encoding/json"
	"strings"
	"testing"
	"time"

	"github.com/teslamotors/vehicle-command/pkg/cache"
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
