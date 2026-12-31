package library

import (
	"context"
	"os"
	"os/exec"
	"strings"
	"testing"
	"time"

	"github.com/teslamotors/vehicle-command/pkg/protocol"
	universal "github.com/teslamotors/vehicle-command/pkg/protocol/protobuf/universalmessage"
)

// The car rejecting this phone's key reports AuthenticationFailed: Rust
// tells "pair again" from any other failure by it. (ErrKeyNotPaired, the
// handshake's answer for a key the car does not know, fell through to
// Failed; only a local ErrNoSession was mapped.)
func TestAKeyTheCarRejectsIsAnAuthenticationFailure(t *testing.T) {
	if got := classify(protocol.ErrKeyNotPaired).Status; got != AuthenticationFailed {
		t.Fatalf("classify(ErrKeyNotPaired) = %d, want AuthenticationFailed (%d)", got, AuthenticationFailed)
	}
}

// The shared library links no raw-HCI Bluetooth stack (go-ble, and the
// logger whose init runs inside the app): the radio is Rust's. (A Go file
// once imported vehicle-command's BLE connector for one small helper, and
// pulled the whole stack in.)
func TestTheSharedLibraryLinksNoRawHCIStack(t *testing.T) {
	goTool, err := exec.LookPath("go")
	if err != nil {
		t.Skip("go tool not available")
	}
	command := exec.Command(goTool, "list", "-deps", "electric-eel-session/cmd/teslable")
	command.Env = append(os.Environ(), "CGO_ENABLED=1")
	output, err := command.CombinedOutput()
	if err != nil {
		t.Fatalf("go list: %v\n%s", err, output)
	}
	var linked []string
	for _, pkg := range strings.Fields(string(output)) {
		if strings.HasPrefix(pkg, "github.com/go-ble/") || strings.HasPrefix(pkg, "github.com/mgutz/logxi") {
			linked = append(linked, pkg)
		}
	}
	if len(linked) > 0 {
		t.Fatalf("libteslable.so links the raw-HCI BLE stack: %s", strings.Join(linked, ", "))
	}
}

// A handshake the car rejects on a reused link (the infotainment asleep,
// INVALID_DOMAINS) reports the failure and keeps the link and its VCSEC
// session: the car answered, so the transport is fine, and the phone key's
// passive entry runs on that link. (It tore the link down, unreported, and a
// dashboard read could make presence flap.)
func TestARejectedInfotainmentHandshakeKeepsThePresenceLink(t *testing.T) {
	backend, vehicle := connectedTesla(t)
	vehicle.fault = universal.MessageFault_E_MESSAGEFAULT_ERROR_INVALID_DOMAINS
	defer backend.disconnect()

	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	result := backend.Execute(ctx, Request{ID: 1, Operation: Connect, Domain: 2, Timeout: time.Second})
	if result.Status == OK {
		t.Fatal("rejected infotainment handshake reported success")
	}
	if _, closed := vehicle.closeRequest(); closed || backend.car == nil {
		t.Fatalf("infotainment handshake rejection (%d: %s) tore down the live VCSEC/passive-entry link", result.Status, result.Error)
	}
}
