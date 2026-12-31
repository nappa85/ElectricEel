package library

import (
	"context"
	"crypto/ecdh"
	"errors"
	"fmt"
	"runtime/debug"
	"strings"
	"sync"
	"sync/atomic"
	"unicode"

	"electric-eel-session/internal/phoneprotocol"
	"github.com/teslamotors/vehicle-command/pkg/cache"
	"github.com/teslamotors/vehicle-command/pkg/protocol"
	universal "github.com/teslamotors/vehicle-command/pkg/protocol/protobuf/universalmessage"
	"github.com/teslamotors/vehicle-command/pkg/vehicle"
	"google.golang.org/protobuf/encoding/protojson"
)

// Tesla is accessed exclusively by Session's operation worker, except the
// Link methods (link.go). It speaks the protocol only: Rust owns the radio,
// the proximity controller, idle timers, key files and retry schedules.
type Tesla struct {
	vin   string
	key   protocol.ECDHPrivateKey
	root  context.Context
	emit  func(Observation)
	fault func(string)
	links LinkSink

	linkMu sync.Mutex
	link   *link // the link Rust opened last

	// conn and car are set while a vehicle session uses a link.
	conn           *link
	car            *vehicle.Vehicle
	observerCancel context.CancelFunc
	observerDone   chan struct{}
	// vcsec is closed once the current link's VCSEC session exists: the
	// authentication responder waits for it (auth.go).
	vcsec   chan struct{}
	passive atomic.Bool
	// internetSessions keeps the car's sessions between internet links, as
	// vehicle-command's own tools do: each message through Tesla's servers
	// is billed, and a cached session spares the handshake before every
	// command. A stale one (the car slept, or Bluetooth used the key since)
	// is refused with fresh session info, and vehicle-command retries.
	internetSessions *cache.SessionCache
	// staleInternet: an operation over an internet link failed. Its
	// sessions are not kept: one the car keeps refusing would otherwise be
	// saved again at each disconnect, and every command fail, each billed.
	staleInternet bool
}

// sessionReady tells the authentication responder that the current link's
// VCSEC session exists. Called on the operation worker, as connect is.
func (t *Tesla) sessionReady() {
	if t.vcsec == nil {
		return
	}
	select {
	case <-t.vcsec:
	default:
		close(t.vcsec)
	}
}

func (t *Tesla) Bind(ctx context.Context, emit func(Observation), fault func(string), links LinkSink) {
	t.root, t.emit, t.fault, t.links = ctx, emit, fault, links
}

func (t *Tesla) observe(event Observation) {
	if t.emit != nil {
		t.emit(event)
	}
}

func (t *Tesla) backgroundGuard() {
	if value := recover(); value != nil && t.fault != nil {
		t.fault(fmt.Sprintf("Tesla background panic=%v\n%s", value, debug.Stack()))
	}
}

func NewTesla(vin string, scalar []byte) (*Tesla, error) {
	if len(vin) != 17 || strings.ContainsFunc(vin, func(r rune) bool { return r < '0' || r > 'Z' || (r > '9' && r < 'A') }) {
		return nil, errors.New("VIN must contain 17 uppercase ASCII letters/digits")
	}
	if len(scalar) != 32 {
		return nil, errors.New("P-256 private scalar must contain 32 bytes")
	}
	if _, err := ecdh.P256().NewPrivateKey(scalar); err != nil {
		return nil, err
	}
	key := protocol.UnmarshalECDHPrivateKey(scalar)
	if key == nil {
		return nil, errors.New("invalid P-256 private scalar")
	}
	return &Tesla{vin: vin, key: key, internetSessions: cache.New(1)}, nil
}

func classify(err error) Result {
	if err == nil {
		return Result{Status: OK}
	}
	status := Failed
	var protocolErr protocol.Error
	var fault *protocol.RoutableMessageError
	switch {
	case errors.As(err, &protocolErr) && protocolErr.MayHaveSucceeded():
		// errors.As (unlike protocol.MayHaveSucceeded) survives wrapping.
		status = Uncertain
	case errors.Is(err, context.Canceled):
		status = Cancelled
	case errors.Is(err, context.DeadlineExceeded):
		status = TimedOut
	case errors.Is(err, protocol.ErrNotConnected):
		status = NotConnected
	case errors.Is(err, protocol.ErrKeyNotPaired) || errors.Is(err, protocol.ErrNoSession) ||
		(errors.As(err, &fault) && fault.Code == universal.MessageFault_E_MESSAGEFAULT_ERROR_INACTIVE_KEY):
		// The vehicle rejected this key: re-pairing is needed.
		status = AuthenticationFailed
	}
	return Result{Status: status, Error: err.Error(), declined: protocol.IsNominalError(err)}
}

func (t *Tesla) disconnect() {
	if t.observerCancel != nil {
		t.observerCancel()
		<-t.observerDone
		t.observerCancel = nil
	}
	if t.car != nil {
		if t.conn != nil && t.conn.internet() && !t.staleInternet {
			_ = t.car.UpdateCachedSessions(t.internetSessions)
			wallTimeOnly(t.internetSessions, t.vin)
		}
		t.car.Disconnect()
		t.car = nil
	}
	t.vcsec = nil
	if t.conn != nil {
		t.conn.Close()
		t.conn = nil
	}
	t.staleInternet = false
}

// wallTimeOnly drops the monotonic reading from the cached sessions' times.
// The car's clock is reckoned from them at the next link (signer's timeZero,
// then each message's expiry): with Go's monotonic clock, which stops while
// the phone sleeps, a cached session would date its messages behind the
// car's clock by the time asleep, and the car would refuse them as expired.
func wallTimeOnly(sessions *cache.SessionCache, vin string) {
	entries, ok := sessions.GetEntry(vin)
	if !ok {
		return
	}
	for i := range entries {
		entries[i].CreatedAt = entries[i].CreatedAt.Round(0)
	}
	_ = sessions.Update(vin, entries)
}

func (t *Tesla) Close() {
	t.disconnect()
	if link := t.takeLink(); link != nil { // opened but never used
		link.Close()
	}
	t.key = nil
}

// linked reports whether an established vehicle session is still usable. One
// whose link is gone is released so nothing reuses it.
func (t *Tesla) linked() bool {
	if t.car != nil && t.conn.isDown() {
		t.disconnect()
	}
	return t.car != nil
}

// authenticate establishes the session for an ABI domain (0 = none) on the
// current link. A link created for this operation is released on failure.
// A reused link is kept unless the failure says the transport is gone or in
// an uncertain state: a vehicle that rejects or does not answer one domain's
// handshake (infotainment asleep, INVALID_DOMAINS) must not cost the live
// VCSEC/passive-entry session.
func (t *Tesla) authenticate(ctx context.Context, domain uint32, fresh bool) error {
	var domains []protocol.Domain
	switch domain {
	case 0: // Explicit unauthenticated enrollment connection.
		return nil
	case 1:
		domains = []protocol.Domain{protocol.DomainVCSEC}
	case 2:
		domains = []protocol.Domain{protocol.DomainInfotainment}
	default:
		return errors.New("invalid authentication domain")
	}
	err := t.car.StartSession(ctx, domains)
	if err != nil {
		if status := classify(err).Status; fresh || status == NotConnected || status == Uncertain {
			t.disconnect()
		}
	} else if domain == 1 {
		t.sessionReady()
	}
	return err
}

// connect starts a vehicle session on the link Rust opened, if there is none
// yet, and authenticates it for domain.
func (t *Tesla) connect(ctx context.Context, domain uint32) error {
	fresh := !t.linked()
	if fresh {
		link := t.takeLink()
		if link == nil {
			return protocol.ErrNotConnected
		}
		t.conn = link
		var sessions *cache.SessionCache
		if link.internet() {
			sessions = t.internetSessions
		}
		car, err := vehicle.NewVehicle(link, t.key, sessions)
		if err != nil && sessions != nil {
			// An unreadable cache costs only the handshake.
			t.internetSessions = cache.New(1)
			car, err = vehicle.NewVehicle(link, t.key, nil)
		}
		if err != nil {
			t.disconnect()
			return err
		}
		t.car = car
		if err := car.Connect(ctx); err != nil {
			t.disconnect()
			return err
		}
		t.startAuthResponder()
	}
	return t.authenticate(ctx, domain, fresh)
}

func (t *Tesla) Execute(ctx context.Context, req Request) Result {
	internet := t.onInternet()
	result := t.execute(ctx, req)
	if internet && dropsInternetSessions(result) {
		t.staleInternet = true
		t.internetSessions = cache.New(1)
	}
	return result
}

// dropsInternetSessions reports whether a result through Tesla's servers
// leaves the sessions unfit to keep: failed (not cancelled), the next link
// makes them anew, a handshake, rather than keep a refused one. A command
// the car declined (`declined`) answered on a good session: kept, or the
// next command would pay another, billed, handshake.
func dropsInternetSessions(result Result) bool {
	return result.Status != OK && result.Status != Cancelled && !result.declined
}

// onInternet reports whether operations go over an internet link: the
// current one, or the one opened for the next.
func (t *Tesla) onInternet() bool {
	if t.conn != nil {
		return t.conn.internet()
	}
	t.linkMu.Lock()
	defer t.linkMu.Unlock()
	return t.link != nil && t.link.internet()
}

func (t *Tesla) execute(ctx context.Context, req Request) Result {
	if err := ctx.Err(); err != nil {
		return classify(err)
	}
	switch req.Operation {
	case PublicKey:
		return Result{Status: OK, Payload: append([]byte(nil), t.key.PublicBytes()...)}
	case PassiveEntry:
		t.passive.Store(req.Domain != 0)
		return Result{Status: OK}
	case EnrollmentStatus:
		return t.enrollment(ctx, req)
	case VehicleCommand:
		return t.command(ctx, req)
	case Disconnect:
		t.disconnect()
		return Result{Status: OK}
	case Connect:
		if req.Domain > 2 {
			return Result{Status: Invalid, Error: "invalid authentication domain"}
		}
		return classify(t.connect(ctx, req.Domain))
	case NavigateGPS:
		if !phoneprotocol.ValidLatLon(req.Latitude, req.Longitude) {
			return Result{Status: Invalid, Error: "invalid coordinates"}
		}
	case NavigateAddress:
		if strings.TrimSpace(req.Text) == "" || len([]rune(req.Text)) > 2000 || strings.ContainsFunc(req.Text, unicode.IsControl) {
			return Result{Status: Invalid, Error: "invalid destination text"}
		}
	case BodyControllerState:
	default:
		return Result{Status: Invalid, Error: "unsupported operation"}
	}
	if !t.linked() {
		return Result{Status: NotConnected, Error: "connect before executing a vehicle operation"}
	}
	var result Result
	switch req.Operation {
	case BodyControllerState:
		if err := t.authenticate(ctx, 1, false); err != nil {
			return classify(err)
		}
		state, err := t.car.BodyControllerState(ctx)
		result = classify(err)
		if err == nil {
			payload, err := (protojson.MarshalOptions{EmitUnpopulated: true}).Marshal(state)
			result = classify(err)
			result.Payload = payload
		}
	case NavigateGPS, NavigateAddress:
		if err := t.authenticate(ctx, 2, false); err != nil {
			return classify(err)
		}
		if req.Operation == NavigateGPS {
			result = classify(t.car.NavigateToGPS(ctx, req.Latitude, req.Longitude, 0))
		} else {
			result = classify(t.car.NavigateToDestination(ctx, strings.TrimSpace(req.Text)))
		}
	}
	if result.Status == Uncertain || result.Status == Cancelled || result.Status == TimedOut || result.Status == NotConnected {
		t.disconnect() // Do not reuse an uncertain/cancelled operation's link.
	}
	return result
}
