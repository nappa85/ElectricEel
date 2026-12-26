package library

import (
	"bytes"
	"context"
	"sync/atomic"
	"time"

	"crypto/ecdh"
	"electric-eel-session/internal/phoneprotocol"
	"github.com/teslamotors/vehicle-command/pkg/protocol"
	"github.com/teslamotors/vehicle-command/pkg/protocol/protobuf/signatures"
	"google.golang.org/protobuf/encoding/protojson"
)

func authenticationLevel(data []byte) (int, bool) {
	request, ok := phoneprotocol.ParseAuthenticationRequest(data)
	level := request.RequestedLevel
	return level, ok && (level == phoneprotocol.AuthLevelUnlock || level == phoneprotocol.AuthLevelDrive)
}

// authTap returns the link's tap for passive entry. It runs on the thread
// that delivers messages, so it never blocks: ordinary command responses are discarded
// here, and only the newest real AuthenticationRequest level is queued (the
// vehicle repeats requests, so an older pending one is obsolete). A replaced
// request is a diagnostic, not a session fault.
func authTap(ctx context.Context, passive *atomic.Bool, requests chan int, logf func(string, ...interface{})) func([]byte) {
	return func(data []byte) {
		if ctx.Err() != nil || !passive.Load() {
			return
		}
		level, ok := authenticationLevel(data)
		if !ok {
			return
		}
		for {
			select {
			case requests <- level:
				return
			default:
			}
			select {
			case <-requests:
				logf("passive entry replaced an unanswered authentication request")
			default:
			}
		}
	}
}

// awaitSession holds an authentication request until the link's VCSEC session
// exists (ready closes), and returns the newest request by then. The vehicle
// asks as soon as the link is up, while connect's session handshake still
// runs: answered before it ends, the request failed with ErrNoSession and the
// vehicle had to ask again. false: the link or the responder ended first.
func awaitSession(ctx context.Context, down, ready <-chan struct{}, requests <-chan int, level int) (int, bool) {
	select {
	case <-ready:
	case <-ctx.Done():
		return 0, false
	case <-down:
		return 0, false
	}
	select {
	case newer := <-requests:
		level = newer
	default:
	}
	return level, true
}

// startAuthResponder answers the vehicle's authentication requests (a pulled
// door handle) on the current link until it ends, once its VCSEC session
// exists.
func (t *Tesla) startAuthResponder() {
	root := t.root
	if root == nil {
		root = context.Background()
	}
	ctx, cancel := context.WithCancel(root)
	t.observerCancel, t.observerDone = cancel, make(chan struct{})
	t.vcsec = make(chan struct{})
	done, link, car, ready := t.observerDone, t.conn, t.car, t.vcsec
	requests := make(chan int, 1)
	link.setTap(authTap(ctx, &t.passive, requests, t.diagnostic))
	go func() {
		defer close(done)
		defer t.backgroundGuard()
		defer link.setTap(nil)
		for {
			select {
			case <-ctx.Done():
				return
			case <-link.down:
				return // Rust noticed, or is told by the link.
			case level := <-requests:
				if !t.passive.Load() {
					continue
				}
				level, ok := awaitSession(ctx, link.down, ready, requests, level)
				if !ok {
					return
				}
				if !t.passive.Load() {
					continue
				}
				sendCtx, sendCancel := context.WithTimeout(ctx, 5*time.Second)
				err := phoneprotocol.SendAuthenticationResponse(sendCtx, car, level)
				sendCancel()
				if ctx.Err() != nil {
					return
				}
				if err == nil {
					t.observe(Observation{Kind: 3, Value: uint32(level)})
				} else {
					failure := classify(err)
					t.observe(Observation{Kind: 4, Status: failure.Status, Error: failure.Error})
				}
			}
		}
	}()
}

func (t *Tesla) enrollment(ctx context.Context, req Request) Result {
	if t.car == nil {
		return classify(protocol.ErrNotConnected)
	}
	key, err := ecdh.P256().NewPublicKey([]byte(req.Text))
	if err != nil {
		return Result{Status: Invalid, Error: "invalid enrollment public key"}
	}
	info, err := t.car.SessionInfo(ctx, key, protocol.DomainVCSEC)
	if err != nil {
		return classify(err)
	}
	if info.GetStatus() != signatures.Session_Info_Status_SESSION_INFO_STATUS_OK {
		return Result{Status: AuthenticationFailed, Error: "requested key is not enrolled"}
	}
	if err := ctx.Err(); err != nil {
		return classify(err)
	}
	if bytes.Equal(key.Bytes(), t.key.PublicBytes()) {
		if err := t.car.StartSession(ctx, []protocol.Domain{protocol.DomainVCSEC}); err != nil {
			return classify(err)
		}
		t.sessionReady()
	}
	payload, err := (protojson.MarshalOptions{}).Marshal(info)
	result := classify(err)
	result.Payload = payload
	return result
}
