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

// Review round 3. These tests FAIL on the current code and PASS once fixed.

// TestReviewRound3KeyNotPairedIsAuthenticationFailure:
//
// Bug: classify maps protocol.ErrNoSession (a local "you forgot to call
// StartSession" programming state) to AuthenticationFailed, but the error the
// vehicle actually produces when it rejects our key - protocol.ErrKeyNotPaired,
// returned by the handshake for UNKNOWN_KEY_ID / KEY_NOT_ON_WHITELIST - falls
// through to the generic Failed. EE_AUTHENTICATION_FAILED is therefore
// unreachable for the real "key removed from the car" case, and Rust cannot
// tell "re-pair needed" from an arbitrary failure.
//
// Desired: a vehicle rejection of the key reports AuthenticationFailed.
func TestReviewRound3KeyNotPairedIsAuthenticationFailure(t *testing.T) {
	if got := classify(protocol.ErrKeyNotPaired).Status; got != AuthenticationFailed {
		t.Fatalf("classify(ErrKeyNotPaired) = %d, want AuthenticationFailed (%d)", got, AuthenticationFailed)
	}
}

// TestReviewRound3SharedLibraryDoesNotLinkRawHCIStack:
//
// Bug: docs/architecture.md says the legacy raw-HCI code is excluded from the
// Harbour build, but bluez/scan.go (now Rust) imported vehicle-command's
// pkg/connector/ble solely for the three-line VehicleLocalName helper. That
// drags go-ble's whole raw HCI socket stack (linux/hci/socket, att, gatt) and
// mgutz/logxi into libteslable.so; logxi's init() runs inside the Qt app
// process when the library is loaded (isatty/env probing, stdout logger).
//
// Desired: cmd/teslable's dependency closure contains no go-ble package
// (Rust computes the beacon name).
func TestReviewRound3SharedLibraryDoesNotLinkRawHCIStack(t *testing.T) {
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

// TestReviewRound3RejectedInfotainmentHandshakeKeepsLivePresenceLink:
//
// Bug: Tesla.connect tears the whole GATT link down (t.disconnect) whenever
// StartSession fails on an already-connected, reused link. Phone-key presence
// keeps that link up with VCSEC authenticated so the car's
// AuthenticationRequests (handle-pull unlock) are answered. Any foreground
// infotainment command or dashboard state query issued while the
// infotainment domain refuses or does not answer the handshake (asleep, older
// firmware, INVALID_DOMAINS ...) therefore kills the passive-entry link,
// without even emitting EE_DISCONNECTED; presence must then rescan/reconnect,
// and repeated dashboard refreshes make it flap.
//
// The vehicle answered the handshake, so the transport is healthy and nothing
// was left half-written. Desired: a handshake rejected by the vehicle on a
// reused link reports the failure but keeps the link and its VCSEC session
// (only transport-level loss/uncertainty retires the link; the link observer
// already detects real drops).
func TestReviewRound3RejectedInfotainmentHandshakeKeepsLivePresenceLink(t *testing.T) {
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
