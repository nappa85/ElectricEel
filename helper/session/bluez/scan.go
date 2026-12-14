package bluez

import (
	"context"
	"crypto/sha1"
	"errors"
	"fmt"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/godbus/dbus"
)

// pollInterval is for one-shot scanning and GATT setup only. The continuous
// phone-key watcher waits for BlueZ events instead of polling the object tree.
const pollInterval = 100 * time.Millisecond

// AdapterOffError preserves the diagnostic while exposing a machine-readable
// radio-power failure to the parent. Callers must not parse Error() prose.
type AdapterOffError struct{ Cause error }

func (e *AdapterOffError) Error() string {
	return fmt.Sprintf("bluez: power on adapter: %s", dbusDetail(e.Cause))
}
func (e *AdapterOffError) Unwrap() error { return e.Cause }

func IsBluetoothOff(err error) bool {
	var off *AdapterOffError
	if errors.As(err, &off) {
		return true
	}
	name, _ := dbusErrorParts(err)
	return name == "org.bluez.Error.NotPowered"
}

// ScanResult describes a discovered vehicle beacon. Path is the org.bluez
// Device1 object path (the identifier Connect needs).
type ScanResult struct {
	Path      dbus.ObjectPath
	LocalName string
	RSSI      int16
	// HasRSSI is true when BlueZ reported an RSSI property on this snapshot.
	// Cached Device1 objects linger after the vehicle stops advertising, but
	// without a fresh RSSI; presence polling must not treat those as live.
	HasRSSI bool
	// AutoConnected marks a link the watcher's pending connect already
	// established. There was no advertisement, so RSSI is a stand-in (0: the
	// vehicle is in range); connect adopts the link instead of tearing it
	// down.
	AutoConnected bool
}

// vehicleBeaconName returns the advertising local name the vehicle exposes
// for a given VIN: "S" + hex(sha1(vin)[:8]) + "C". It matches upstream
// pkg/connector/ble.VehicleLocalName (guarded by a test) without linking
// go-ble's raw-HCI stack into the shared library.
func vehicleBeaconName(vin string) string {
	digest := sha1.Sum([]byte(vin))
	return fmt.Sprintf("S%02xC", digest[:8])
}

// scan finds the vehicle's beacon. If this call started discovery, it
// stops it on the way out. If another caller (presenceLoop's Watcher)
// already had discovery open, that session is left running - a dashboard
// refresh must not tear down the phone-key scanner.
func scan(ctx context.Context, bus dbusBus, adapterID, vin string) (*ScanResult, error) {
	started := time.Now()
	name := vehicleBeaconName(vin)

	adapterPath, err := findAdapter(ctx, bus, adapterID)
	if err != nil {
		return nil, err
	}
	if err := ensurePowered(ctx, bus, adapterPath); err != nil {
		return nil, err
	}
	// Best-effort filter: restricting discovery to LE keeps the scan on the
	// car's PHY and avoids classic (BR/EDR) traffic. Failure is tolerated
	// because an unfiltered scan still finds the car.
	_ = setDiscoveryFilter(ctx, bus, adapterPath)

	already, _ := adapterIsDiscovering(ctx, bus, adapterPath)
	if err := startDiscovery(ctx, bus, adapterPath); err != nil {
		bus.logf("scan start failed: %s", dbusDetail(err))
		return nil, fmt.Errorf("bluez: start discovery: %w", err)
	}
	bus.logf("scan started adapter=%s alreadyDiscovering=%v", adapterPath, already)
	if !already {
		defer func() {
			// The scan deadline may have expired; still try to release discovery.
			stopCtx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
			defer cancel()
			stopDiscovery(stopCtx, bus, adapterPath)
		}()
	}

	polls := 0
	for {
		polls++
		result, err := findBeacon(ctx, bus, adapterPath, name)
		if err != nil {
			bus.logf("scan ended error after=%s polls=%d: %v", time.Since(started).Round(time.Millisecond), polls, err)
			return nil, err
		}
		if result != nil && result.HasRSSI {
			bus.logf("scan found beacon after=%s polls=%d rssiPresent=%v rssi=%d", time.Since(started).Round(time.Millisecond), polls, result.HasRSSI, result.RSSI)
			return result, nil
		}
		if result != nil {
			bus.logf("scan ignoring stale cached device without fresh RSSI after=%s polls=%d", time.Since(started).Round(time.Millisecond), polls)
		}
		select {
		case <-ctx.Done():
			bus.logf("scan ended timeout after=%s polls=%d: %v", time.Since(started).Round(time.Millisecond), polls, ctx.Err())
			return nil, ctx.Err()
		case <-time.After(pollInterval):
		}
	}
}

// Watcher keeps BlueZ discovery running and delivers fresh vehicle
// advertisements through Wait, without scan()'s per-call
// Start/StopDiscovery churn.
type Watcher struct {
	bus         dbusBus
	adapterPath dbus.ObjectPath
	name        string
	// adapterMatch and ifaceMatch stay registered for the watcher's life.
	// deviceMatch follows the vehicle (see followDevice) and, like
	// matchedPath and stopped, is guarded by discoveryMu.
	adapterMatch []dbus.MatchOption
	ifaceMatch   []dbus.MatchOption
	deviceMatch  []dbus.MatchOption
	matchedPath  dbus.ObjectPath
	stopped      bool
	signalCh     chan *dbus.Signal
	signalStop   chan struct{}
	signalDone   chan struct{}
	updates      chan struct{}
	pending      *ScanResult
	pendingAt    time.Time
	paused       bool
	stopOnce     sync.Once
	discoveryMu  sync.Mutex
	signalMu     sync.Mutex
	devicePath   dbus.ObjectPath
	// rssiReading is set while an RSSI property read runs off the signal
	// loop; a newer advertisement during that read needs no second read.
	rssiReading atomic.Bool
	// adapterChanged is set by adapter PropertiesChanged signals; with
	// checkedAt (discoveryMu) it lets ensureDiscovering skip the D-Bus
	// reads while nothing suggests discovery stopped.
	adapterChanged atomic.Bool
	checkedAt      time.Time
	// passive (signalMu) replaces continuous discovery with a pending
	// Device1.Connect once the vehicle is known (see pendingConnect).
	// passiveFailed (signalMu) falls back to discovery when pending connects
	// keep failing at once. passiveStopped, connectCancel, connectDone and
	// connectPath (discoveryMu) own the pending-connect goroutine.
	passive        bool
	passiveFailed  bool
	passiveStopped bool
	connectCancel  context.CancelFunc
	connectDone    chan struct{}
	connectPath    dbus.ObjectPath
	// connectInFlight is the kind of call (connectNone, connectViaDevice,
	// connectViaAdapter) the pending-connect goroutine is waiting on.
	// connectLeft is the kind of call it abandoned when cancelled; it is
	// written before connectDone closes and read only after.
	connectInFlight atomic.Int32
	connectLeft     int32
	// connectByAddress records whether bluetoothd offers the experimental
	// Adapter1.ConnectDevice (cdUnknown, cdAvailable, cdUnavailable). When it
	// does, the pending connect goes by address and survives BlueZ deleting
	// the vehicle's object (it does so whenever a connect to an unpaired
	// device fails).
	connectByAddress atomic.Int32
	// addressType (discoveryMu) caches the vehicle's Device1.AddressType,
	// since the object may be gone when the next ConnectDevice is issued.
	addressType string
	// linkDropped is signalled when the vehicle's Connected turns false, so
	// a held link (holdLink) is followed by a new connect at once.
	linkDropped chan struct{}
}

const (
	cdUnknown int32 = iota
	cdAvailable
	cdUnavailable
)

// Kinds of pending-connect call.
const (
	connectNone int32 = iota
	connectViaDevice
	connectViaAdapter
)

// AddressTypePublic is the BlueZ AddressType of a public Bluetooth address,
// the kind Tesla vehicles use.
const AddressTypePublic = "public"

// discoveryRecheck bounds how long the watcher trusts that discovery is still
// running without an adapter signal saying otherwise.
const discoveryRecheck = 10 * time.Second

// Passive mode keeps a Device1.Connect to the vehicle pending while it is
// away. For a pending LE connection the kernel scans passively with an accept
// list holding only the vehicle (filter policy "ignore not in accept list",
// seen in a field capture), so the controller reports no other device and
// wakes the phone only when the vehicle appears and the link comes up. A call
// that ends after pendingConnectFastFail or more (kernel or bluetoothd
// timeout: the vehicle is away) is reissued at once. A call that fails sooner
// is retried after a backoff starting at pendingConnectRetry, and after
// pendingConnectMaxFast such failures in a row the watcher falls back to
// discovery. Variables so tests can shorten them.
//
// With Adapter1.ConnectDevice the same holds without a Device1 object, so a
// failed attempt no longer strands passive mode: an attempt the kernel ends
// (40 s of awake time, L2CAP_CONN_TIMEOUT) is reissued at once, and fast
// failures (bluetoothd still finishing an abandoned attempt) back off up to
// pendingConnectMaxBackoff before falling back after pendingConnectMaxFastCD.
// ConnectDevice refuses an address BlueZ still holds an object for
// (org.bluez.Error.AlreadyExists, e.g. right after a disconnect): that
// attempt goes through the object's Device1.Connect instead.
var (
	pendingConnectTimeout    = 5 * time.Minute
	pendingConnectRetry      = 2 * time.Second
	pendingConnectFastFail   = 5 * time.Second
	pendingConnectMaxFast    = 5
	pendingConnectMaxFastCD  = 20
	pendingConnectMaxBackoff = 30 * time.Second
	// linkHoldRefresh is how often a held link is reported again (holdLink).
	// Presence only connects to a target under 4 s old.
	linkHoldRefresh = time.Second
)

// newWatcher starts discovery on adapterID (or the first available adapter)
// and returns a Watcher ready for repeated Wait calls. Callers must call
// Stop when done to turn discovery back off.
func newWatcher(ctx context.Context, bus dbusBus, adapterID, vin string) (*Watcher, error) {
	adapterPath, err := findAdapter(ctx, bus, adapterID)
	if err != nil {
		return nil, err
	}
	if err := ensurePowered(ctx, bus, adapterPath); err != nil {
		return nil, err
	}
	_ = setDiscoveryFilter(ctx, bus, adapterPath)
	w := &Watcher{bus: bus, adapterPath: adapterPath, name: vehicleBeaconName(vin), updates: make(chan struct{}, 1), linkDropped: make(chan struct{}, 1)}
	w.adapterMatch = propertiesRule(dbus.WithMatchObjectPath(adapterPath))
	if err := bus.addMatch(w.adapterMatch...); err != nil {
		return nil, fmt.Errorf("bluez: subscribe to adapter state: %w", err)
	}
	w.ifaceMatch = []dbus.MatchOption{
		dbus.WithMatchSender(bluezService), dbus.WithMatchInterface(objMgrIface),
		dbus.WithMatchMember("InterfacesAdded"), dbus.WithMatchObjectPath("/"),
	}
	if err := bus.addMatch(w.ifaceMatch...); err != nil {
		_ = bus.removeMatch(w.adapterMatch...)
		return nil, fmt.Errorf("bluez: subscribe to discovered devices: %w", err)
	}
	// Until the vehicle is identified, every device's updates are needed to
	// spot its name; followDevice narrows this rule once it is known.
	w.deviceMatch = deviceRule(adapterPath, "")
	if err := bus.addMatch(w.deviceMatch...); err != nil {
		_ = bus.removeMatch(w.adapterMatch...)
		_ = bus.removeMatch(w.ifaceMatch...)
		return nil, fmt.Errorf("bluez: subscribe to advertisements: %w", err)
	}
	w.signalCh = make(chan *dbus.Signal, 128)
	w.signalStop = make(chan struct{})
	w.signalDone = make(chan struct{})
	bus.subscribeSignals(w.signalCh)
	// Seed identity, never liveness: BlueZ can retain RSSI after departure.
	initial, err := findBeacon(ctx, bus, adapterPath, w.name)
	if initial != nil {
		w.devicePath = initial.Path
	}
	go w.observeRSSIUpdates()
	w.probeConnectDevice(ctx)
	if err == nil {
		err = startDiscovery(ctx, bus, adapterPath)
	}
	if err != nil {
		stopCtx, stopCancel := context.WithTimeout(context.Background(), 5*time.Second)
		w.Stop(stopCtx)
		stopCancel()
		return nil, fmt.Errorf("bluez: start watcher: %w", err)
	}
	bus.logf("event watcher started adapter=%s", adapterPath)
	return w, nil
}

// observeRSSIUpdates records actual Device1.PropertiesChanged RSSI signals.
// GetManagedObjects may report the same cached RSSI indefinitely, so counting
// snapshots alone cannot establish whether the controller heard a new beacon.
// A separate signal channel keeps the GATT rxLoop's notifications intact.
func (w *Watcher) observeRSSIUpdates() {
	defer close(w.signalDone)
	for {
		select {
		case <-w.signalStop:
			return
		case sig, ok := <-w.signalCh:
			if !ok || sig == nil {
				return
			}
			if len(sig.Body) < 2 {
				continue
			}
			path := sig.Path
			var changed map[string]dbus.Variant
			switch sig.Name {
			case objMgrIface + ".InterfacesAdded":
				var ok bool
				path, ok = sig.Body[0].(dbus.ObjectPath)
				if !ok {
					continue
				}
				ifaces, ok := sig.Body[1].(map[string]map[string]dbus.Variant)
				if !ok {
					continue
				}
				changed = ifaces[deviceIface]
			case propsIface + ".PropertiesChanged":
				iface, _ := sig.Body[0].(string)
				if iface == adapterIface && path == w.adapterPath {
					w.adapterChanged.Store(true)
					w.wake()
					continue
				}
				if iface != deviceIface {
					continue
				}
				changed, _ = sig.Body[1].(map[string]dbus.Variant)
			default:
				continue
			}
			if !strings.HasPrefix(string(path), string(w.adapterPath)+"/dev_") {
				continue
			}
			name, named := advertisedName(changed, w.name)
			w.signalMu.Lock()
			previous := w.devicePath
			// Once identified, the vehicle keeps its object: the path is
			// derived from its address. After a GATT connection BlueZ
			// replaces Name with the GAP Device Name, the vehicle's
			// user-set name (field capture, 0.4.0-5), which must not make
			// the watcher forget the vehicle.
			if named && name == w.name {
				w.devicePath = path
			}
			moved := w.devicePath != previous
			target := path == w.devicePath && !w.paused
			w.signalMu.Unlock()
			if moved {
				// Wait moves the D-Bus subscription to the new identity.
				w.wake()
			}
			if !target {
				continue
			}
			if connected, ok := variantBool(changed["Connected"]); ok {
				if connected {
					// Not paused, so the link came from the pending connect
					// (or another client): hand it to presence.
					w.recordAutoConnected(path, true)
				} else {
					select {
					case w.linkDropped <- struct{}{}:
					default:
					}
				}
				continue
			}
			if rssi, ok := variantInt16(changed["RSSI"]); ok {
				w.record(path, rssi)
			} else if advertisementUpdate(changed) && w.rssiReading.CompareAndSwap(false, true) {
				// Never block signal delivery on a D-Bus round trip: godbus
				// reorders signals once a subscriber channel is full.
				go w.readRSSI(path)
			}
			// Trusted alone cannot revive cached RSSI.
		}
	}
}

// readRSSI fetches the RSSI of an advertisement whose PropertiesChanged
// signal omitted it.
func (w *Watcher) readRSSI(path dbus.ObjectPath) {
	defer w.rssiReading.Store(false)
	ctx, cancel := context.WithTimeout(context.Background(), 400*time.Millisecond)
	defer cancel()
	go func() {
		select {
		case <-w.signalStop:
			cancel()
		case <-ctx.Done():
		}
	}()
	v, err := w.bus.object(bluezService, path).getProp(ctx, deviceIface, "RSSI")
	if err != nil {
		return
	}
	if rssi, ok := variantInt16(v); ok {
		w.record(path, rssi)
	}
}

// record publishes a fresh advertisement for Wait unless discovery is paused
// or the target identity changed meanwhile.
func (w *Watcher) record(path dbus.ObjectPath, rssi int16) {
	w.signalMu.Lock()
	if w.paused || path != w.devicePath {
		w.signalMu.Unlock()
		return
	}
	w.pendingAt = time.Now()
	w.pending = &ScanResult{Path: path, LocalName: w.name, RSSI: rssi, HasRSSI: true}
	w.signalMu.Unlock()
	w.wake()
}

// recordAutoConnected publishes a link that came up without presence asking
// for it (the pending connect). announce logs it: holdLink refreshes quietly.
func (w *Watcher) recordAutoConnected(path dbus.ObjectPath, announce bool) {
	w.signalMu.Lock()
	if w.paused || path != w.devicePath {
		w.signalMu.Unlock()
		return
	}
	w.pendingAt = time.Now()
	w.pending = &ScanResult{Path: path, LocalName: w.name, HasRSSI: true, AutoConnected: true}
	w.signalMu.Unlock()
	if announce {
		w.bus.logf("watcher vehicle connected (pending connect)")
	}
	w.wake()
}

// SetPassive switches between continuous discovery (off) and keeping a
// connection to the vehicle pending (on).
func (w *Watcher) SetPassive(on bool) {
	w.signalMu.Lock()
	changed := w.passive != on
	w.passive = on
	w.signalMu.Unlock()
	if !changed {
		return
	}
	w.discoveryMu.Lock()
	w.checkedAt = time.Time{}
	w.discoveryMu.Unlock()
	w.bus.logf("watcher passive=%v", on)
	w.wake()
}

// ClearPassiveFailure lets passive mode run again after it fell back to
// discovery, e.g. once a connection succeeded.
func (w *Watcher) ClearPassiveFailure() {
	w.signalMu.Lock()
	failed := w.passiveFailed
	w.passiveFailed = false
	w.signalMu.Unlock()
	if failed {
		w.wake()
	}
}

// startPendingConnect stops continuous discovery and keeps a Device1.Connect
// pending. Caller holds discoveryMu.
func (w *Watcher) startPendingConnect() {
	if w.connectDone != nil {
		select {
		case <-w.connectDone:
			w.connectCancel, w.connectDone = nil, nil
		default:
			return // still pending
		}
	}
	w.signalMu.Lock()
	path := w.devicePath
	w.signalMu.Unlock()
	if path == "" {
		return
	}
	if w.connectByAddress.Load() != cdUnavailable && w.addressType == "" {
		w.addressType = readAddressType(w.bus, path)
	}
	if !w.passiveStopped {
		w.passiveStopped = true
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		stopDiscovery(ctx, w.bus, w.adapterPath)
		cancel()
		w.bus.logf("watcher passive: continuous discovery stopped, connection to %s kept pending", path)
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	w.connectCancel, w.connectDone, w.connectPath = cancel, done, path
	w.connectLeft = connectNone
	go w.pendingConnect(ctx, path, w.addressType, done)
}

// stopPendingConnect ends the pending connection. An attempt still in flight
// is aborted in bluetoothd too, unless the link just came up. Caller holds
// discoveryMu.
func (w *Watcher) stopPendingConnect() {
	w.passiveStopped = false
	if w.connectCancel == nil {
		return
	}
	w.connectCancel()
	<-w.connectDone
	w.connectCancel, w.connectDone = nil, nil
	left := w.connectLeft
	if left == connectNone {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	connected, err := deviceConnected(ctx, w.bus, w.connectPath)
	cancel()
	if err == nil && connected {
		return
	}
	if left == connectViaAdapter {
		// bluetoothd tracks a ConnectDevice attempt by address only; it ends
		// when the vehicle connects or the kernel gives up.
		w.bus.logf("watcher pending connect: ConnectDevice attempt left to bluetoothd")
		return
	}
	abortDeviceConnect(w.bus, w.connectPath)
}

// ConnectsByAddress reports whether bluetoothd offers Adapter1.ConnectDevice
// (bluetoothd -E), so the phone can sleep while the vehicle is away: the
// pending connection wakes it when the vehicle appears.
func (w *Watcher) ConnectsByAddress() bool {
	return w.connectByAddress.Load() == cdAvailable
}

// CanConnectByAddress reports whether passive mode can start before this
// process ever connected: bluetoothd offers ConnectDevice and the vehicle's
// object (hence its address) is known.
func (w *Watcher) CanConnectByAddress() bool {
	w.signalMu.Lock()
	known := w.devicePath != ""
	w.signalMu.Unlock()
	return known && w.connectByAddress.Load() == cdAvailable
}

// SeedVehicle restores the vehicle's address saved by an earlier run, so
// passive mode can keep a ConnectDevice pending before the vehicle is seen
// again. BlueZ names a device object after its address, so the path is known
// even while BlueZ holds no object for it. Only used with ConnectDevice: a
// pending Device1.Connect needs the object itself. Returns whether the
// address was taken. The caller validates the address (uppercase
// AA:BB:CC:DD:EE:FF).
func (w *Watcher) SeedVehicle(address, addressType string) bool {
	if w.connectByAddress.Load() != cdAvailable || len(address) != 17 {
		return false
	}
	path := w.adapterPath + dbus.ObjectPath("/dev_"+strings.ReplaceAll(address, ":", "_"))
	w.signalMu.Lock()
	if w.devicePath != "" {
		w.signalMu.Unlock()
		return false
	}
	w.devicePath = path
	w.signalMu.Unlock()
	w.discoveryMu.Lock()
	if w.addressType == "" {
		w.addressType = addressType
	}
	w.discoveryMu.Unlock()
	w.bus.logf("watcher vehicle address restored from the config")
	w.wake()
	return true
}

// VehicleAddress returns the vehicle's address and address type, or "" while
// the vehicle is unknown.
func (w *Watcher) VehicleAddress() (address, addressType string) {
	w.signalMu.Lock()
	path := w.devicePath
	w.signalMu.Unlock()
	address = deviceAddress(path)
	if address == "" {
		return "", ""
	}
	w.discoveryMu.Lock()
	addressType = w.addressType
	w.discoveryMu.Unlock()
	if addressType == "" {
		addressType = readAddressType(w.bus, path)
	}
	return address, addressType
}

// probeConnectDevice checks once whether bluetoothd exposes the experimental
// Adapter1.ConnectDevice (bluetoothd -E). A failed probe leaves it unknown:
// the first pending connect then finds out by trying.
func (w *Watcher) probeConnectDevice(ctx context.Context) {
	probeCtx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	body, err := w.bus.object(bluezService, w.adapterPath).call(probeCtx, introspectIface+".Introspect")
	if err != nil || len(body) != 1 {
		w.bus.logf("watcher ConnectDevice probe failed: %s", dbusDetail(err))
		return
	}
	xml, _ := body[0].(string)
	if strings.Contains(xml, `"ConnectDevice"`) {
		w.connectByAddress.Store(cdAvailable)
		w.bus.logf("watcher ConnectDevice available: pending connect by address")
	} else {
		w.connectByAddress.Store(cdUnavailable)
		w.bus.logf("watcher ConnectDevice unavailable (bluetoothd without -E): pending Device1.Connect")
	}
}

// readAddressType returns the vehicle's Device1.AddressType, or "public"
// (what Tesla vehicles use) when the object cannot be read.
func readAddressType(bus dbusBus, path dbus.ObjectPath) string {
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	v, err := bus.object(bluezService, path).getProp(ctx, deviceIface, "AddressType")
	if t, ok := variantString(v); err == nil && ok && (t == AddressTypePublic || t == "random") {
		return t
	}
	bus.logf("watcher vehicle AddressType unreadable (%s); assuming public", dbusDetail(err))
	return AddressTypePublic
}

// deviceAddress turns /org/bluez/hciN/dev_AA_BB_CC_DD_EE_FF into
// AA:BB:CC:DD:EE:FF.
func deviceAddress(path dbus.ObjectPath) string {
	s := string(path)
	i := strings.LastIndex(s, "/dev_")
	if i < 0 {
		return ""
	}
	addr := strings.ReplaceAll(s[i+len("/dev_"):], "_", ":")
	if len(addr) != 17 {
		return ""
	}
	return addr
}

// connectDeviceByAddress issues Adapter1.ConnectDevice, which needs no
// Device1 object and returns the device's object path once connected.
func connectDeviceByAddress(ctx context.Context, bus dbusBus, adapterPath dbus.ObjectPath, address, addressType string) (dbus.ObjectPath, error) {
	body, err := bus.object(bluezService, adapterPath).call(ctx, adapterIface+".ConnectDevice", map[string]dbus.Variant{
		"Address":     dbus.MakeVariant(address),
		"AddressType": dbus.MakeVariant(addressType),
	})
	if err != nil {
		return "", err
	}
	if len(body) == 1 {
		if path, ok := body[0].(dbus.ObjectPath); ok {
			return path, nil
		}
	}
	return "", nil
}

// pendingConnect keeps a connection to the vehicle outstanding until it
// connects or ctx ends: Adapter1.ConnectDevice when bluetoothd offers it,
// Device1.Connect otherwise.
func (w *Watcher) pendingConnect(ctx context.Context, path dbus.ObjectPath, addressType string, done chan struct{}) {
	defer close(done)
	fast := 0
	backoff := pendingConnectRetry
	address := deviceAddress(path)
	// viaObject sends the next attempt through Device1.Connect even with
	// ConnectDevice available: BlueZ still holds the vehicle's object.
	viaObject := false
	for ctx.Err() == nil {
		if connected, err := deviceConnected(ctx, w.bus, path); err == nil && connected {
			w.holdLink(ctx, path)
			fast, backoff = 0, pendingConnectRetry
			continue
		}
		byAddress := !viaObject && address != "" && w.connectByAddress.Load() != cdUnavailable
		viaObject = false
		kind := connectViaDevice
		if byAddress {
			kind = connectViaAdapter
		}
		started := time.Now()
		callCtx, cancel := context.WithTimeout(ctx, pendingConnectTimeout)
		w.connectInFlight.Store(kind)
		var err error
		if byAddress {
			var linked dbus.ObjectPath
			linked, err = connectDeviceByAddress(callCtx, w.bus, w.adapterPath, address, addressType)
			if err == nil && linked != "" {
				path = linked
			}
		} else {
			_, err = w.bus.object(bluezService, path).call(callCtx, deviceIface+".Connect")
		}
		w.connectInFlight.Store(connectNone)
		cancel()
		elapsed := time.Since(started)
		if err != nil && ctx.Err() != nil {
			// Cancelled mid-call: stopPendingConnect decides whether
			// bluetoothd must abandon the attempt too.
			w.connectLeft = kind
			return
		}
		if byAddress && isUnknownMethod(err) {
			w.connectByAddress.Store(cdUnavailable)
			w.bus.logf("watcher ConnectDevice unavailable (bluetoothd without -E): pending Device1.Connect")
			continue
		}
		if byAddress && isAlreadyExists(err) {
			// The method exists, so ConnectDevice stays the default.
			w.connectByAddress.Store(cdAvailable)
			w.bus.logf("watcher ConnectDevice: BlueZ still holds the vehicle's object; pending Device1.Connect")
			viaObject = true
			continue
		}
		if byAddress && err == nil {
			w.connectByAddress.Store(cdAvailable)
		}
		if err == nil {
			w.bus.logf("watcher pending connect: vehicle connected after %s (byAddress=%v)", elapsed.Round(time.Millisecond), byAddress)
			w.holdLink(ctx, path)
			fast, backoff = 0, pendingConnectRetry
			continue
		}
		if ctx.Err() != nil {
			return
		}
		w.bus.logf("watcher pending connect ended after %s (byAddress=%v): %s", elapsed.Round(time.Millisecond), byAddress, dbusDetail(err))
		if elapsed >= pendingConnectFastFail {
			// The kernel ended a long attempt: the vehicle is away. Reissue
			// at once so no window passes without a request pending.
			fast, backoff = 0, pendingConnectRetry
			continue
		}
		fast++
		limit := pendingConnectMaxFast
		if byAddress {
			limit = pendingConnectMaxFastCD
		}
		if fast >= limit {
			w.signalMu.Lock()
			w.passiveFailed = true
			w.signalMu.Unlock()
			w.bus.logf("watcher pending connect keeps failing; back to discovery")
			w.wake()
			return
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(backoff):
		}
		if backoff *= 2; backoff > pendingConnectMaxBackoff {
			backoff = pendingConnectMaxBackoff
		}
	}
}

// holdLink reports a link that is up and keeps it pending, without a new
// connect, until it drops or ctx ends (presence pausing the watcher to take
// it). Presence may be backing off after failed attempts and skip the report;
// Wait drops results older than 5 s, so the link is reported again every
// linkHoldRefresh. Returning at once instead made the watcher start the next
// pending connect, find the link still up and report it again, every few
// milliseconds for as long as the link lasted (field logs, 0.5.1).
func (w *Watcher) holdLink(ctx context.Context, path dbus.ObjectPath) {
	select {
	case <-w.linkDropped: // a notice from an earlier link
	default:
	}
	w.recordAutoConnected(path, true)
	for {
		timer := time.NewTimer(linkHoldRefresh)
		select {
		case <-ctx.Done():
			timer.Stop()
			return
		case <-w.linkDropped:
		case <-timer.C:
		}
		timer.Stop()
		connected, err := deviceConnected(ctx, w.bus, path)
		if ctx.Err() != nil {
			return
		}
		if err != nil || !connected {
			w.bus.logf("watcher vehicle link dropped before presence took it")
			return
		}
		w.recordAutoConnected(path, false)
	}
}

// isUnknownMethod reports whether bluetoothd lacks the called method.
func isUnknownMethod(err error) bool {
	return DBusErrorName(err) == "org.freedesktop.DBus.Error.UnknownMethod"
}

// isAlreadyExists reports whether Adapter1.ConnectDevice refused an address
// BlueZ already holds a device object for.
func isAlreadyExists(err error) bool {
	return DBusErrorName(err) == "org.bluez.Error.AlreadyExists"
}

func advertisedName(props map[string]dbus.Variant, want string) (string, bool) {
	name, hasName := variantString(props["Name"])
	alias, hasAlias := variantString(props["Alias"])
	if hasName && name == want {
		return name, true
	}
	if hasAlias && alias == want {
		return alias, true
	}
	if hasName {
		return name, true
	}
	return alias, hasAlias
}

func advertisementUpdate(props map[string]dbus.Variant) bool {
	for _, key := range []string{"ManufacturerData", "ServiceData", "AdvertisingFlags", "TxPower"} {
		if _, ok := props[key]; ok {
			return true
		}
	}
	return false
}

func (w *Watcher) wake() {
	select {
	case w.updates <- struct{}{}:
	default:
	}
}

// Wait consumes the latest fresh advertisement delivered by the observer.
// It does not enumerate BlueZ objects; cached RSSI alone cannot trigger it.
// Discovery is continuous while disconnected. No beacon is (nil, nil).
func (w *Watcher) Wait(ctx context.Context) (*ScanResult, error) {
	if err := w.ensureDiscovering(ctx); err != nil {
		return nil, err
	}
	for {
		w.followDevice()
		if ctx.Err() != nil {
			return nil, nil
		}
		w.signalMu.Lock()
		result := w.pending
		if w.paused || time.Since(w.pendingAt) > 5*time.Second {
			result = nil
		}
		w.pending = nil
		w.signalMu.Unlock()
		if result != nil && ctx.Err() == nil {
			return result, nil
		}
		select {
		case <-ctx.Done():
			return nil, nil
		case <-w.signalDone:
			return nil, errors.New("bluez: watcher signal listener stopped")
		case <-w.updates:
			if err := w.ensureDiscovering(ctx); err != nil {
				return nil, err
			}
		}
	}
}

// propertiesRule matches BlueZ PropertiesChanged signals on the given path.
func propertiesRule(path dbus.MatchOption) []dbus.MatchOption {
	return []dbus.MatchOption{
		dbus.WithMatchSender(bluezService),
		dbus.WithMatchInterface(propsIface),
		dbus.WithMatchMember("PropertiesChanged"),
		path,
	}
}

// deviceRule matches the vehicle's own Device1 updates, or every device's
// while the vehicle is unknown.
func deviceRule(adapterPath, device dbus.ObjectPath) []dbus.MatchOption {
	if device == "" {
		return propertiesRule(dbus.WithMatchPathNamespace(adapterPath))
	}
	return propertiesRule(dbus.WithMatchObjectPath(device))
}

// followDevice keeps the advertisement subscription on the vehicle's object.
// With DuplicateData every advertisement of every nearby device is a D-Bus
// signal; subscribing to all of them woke the process hundreds of times a
// second in a crowded place. A vehicle that reappears under another address
// is announced by InterfacesAdded, which stays subscribed, and the observer
// then wakes Wait to move the rule. A failed move keeps the old rule.
func (w *Watcher) followDevice() {
	w.discoveryMu.Lock()
	defer w.discoveryMu.Unlock()
	w.signalMu.Lock()
	target := w.devicePath
	w.signalMu.Unlock()
	if w.stopped || target == w.matchedPath {
		return
	}
	rule := deviceRule(w.adapterPath, target)
	if err := w.bus.addMatch(rule...); err != nil {
		w.bus.logf("watcher subscription move failed device=%q: %s", target, dbusDetail(err))
		return
	}
	_ = w.bus.removeMatch(w.deviceMatch...)
	w.deviceMatch, w.matchedPath = rule, target
	w.bus.logf("watcher subscribed device=%q", target)
}

// ensureDiscovering powers the adapter and starts LE discovery if BlueZ
// is not already scanning. Safe to call on every Wait: a live discovery
// session is a no-op.
func (w *Watcher) ensureDiscovering(ctx context.Context) error {
	w.discoveryMu.Lock()
	defer w.discoveryMu.Unlock()
	w.signalMu.Lock()
	paused, passive := w.paused, w.passive && !w.passiveFailed
	w.signalMu.Unlock()
	if paused {
		return nil
	}
	if passive {
		w.startPendingConnect()
		return nil
	}
	if w.connectCancel != nil || w.passiveStopped {
		w.stopPendingConnect()
		w.checkedAt = time.Time{}
	}
	if !w.adapterChanged.Swap(false) && !w.checkedAt.IsZero() && time.Since(w.checkedAt) < discoveryRecheck {
		return nil
	}
	if err := ensurePowered(ctx, w.bus, w.adapterPath); err != nil {
		w.adapterChanged.Store(true)
		return err
	}
	discovering, err := adapterIsDiscovering(ctx, w.bus, w.adapterPath)
	if err == nil && discovering {
		w.checkedAt = time.Now()
		return nil
	}
	w.bus.logf("watcher discovery lost adapter=%s readError=%v", w.adapterPath, err)
	_ = setDiscoveryFilter(ctx, w.bus, w.adapterPath)
	if err := startDiscovery(ctx, w.bus, w.adapterPath); err != nil {
		w.adapterChanged.Store(true)
		w.bus.logf("watcher discovery restart failed: %s", dbusDetail(err))
		return err
	}
	w.checkedAt = time.Now()
	return nil
}

// Stop turns discovery back off. Safe to call more than once.
func (w *Watcher) Stop(ctx context.Context) {
	w.stopOnce.Do(func() {
		w.signalMu.Lock()
		w.paused = true
		w.pending = nil
		w.signalMu.Unlock()
		w.bus.logf("watcher stopping adapter=%s", w.adapterPath)
		w.discoveryMu.Lock()
		defer w.discoveryMu.Unlock()
		w.stopped = true
		w.stopPendingConnect()
		_ = w.bus.removeMatch(w.deviceMatch...)
		_ = w.bus.removeMatch(w.adapterMatch...)
		_ = w.bus.removeMatch(w.ifaceMatch...)
		w.bus.unsubscribeSignals(w.signalCh)
		close(w.signalStop)
		<-w.signalDone
		stopDiscovery(ctx, w.bus, w.adapterPath)
	})
}

// Pause drops pending advertisements while GATT is active. Continuous
// discovery resumes on link loss; no long scan-off windows while away.
func (w *Watcher) Pause(ctx context.Context) {
	w.discoveryMu.Lock()
	defer w.discoveryMu.Unlock()
	w.signalMu.Lock()
	if w.paused {
		w.signalMu.Unlock()
		return
	}
	w.paused = true
	w.pending = nil
	w.signalMu.Unlock()
	w.stopPendingConnect()
	// Resume must restart discovery on the next Wait, not trust the cache.
	w.checkedAt = time.Time{}
	stopDiscovery(ctx, w.bus, w.adapterPath)
}

func (w *Watcher) Resume() {
	w.signalMu.Lock()
	if w.paused {
		w.pending = nil
	}
	w.paused = false
	w.signalMu.Unlock()
}

// managedObjects returns BlueZ's full object tree keyed by object path.
func managedObjects(ctx context.Context, bus dbusBus) (map[dbus.ObjectPath]map[string]map[string]dbus.Variant, error) {
	body, err := bus.object(bluezService, "/").call(ctx, objMgrIface+".GetManagedObjects")
	if err != nil {
		return nil, fmt.Errorf("bluez: enumerate objects: %w", err)
	}
	if len(body) != 1 {
		return nil, errors.New("bluez: unexpected GetManagedObjects reply")
	}
	m, ok := body[0].(map[dbus.ObjectPath]map[string]map[string]dbus.Variant)
	if !ok {
		return nil, fmt.Errorf("bluez: unexpected GetManagedObjects reply type %T", body[0])
	}
	return m, nil
}

// findAdapter locates the org.bluez Adapter1 object. If adapterID names a
// specific controller ("hci0", ...), that one is required; otherwise a
// powered adapter is preferred (stable path order). Picking an unpowered
// extra Adapter1 at random made Watch fail with "power on adapter" while
// a later refresh happened to land on hci0.
func findAdapter(ctx context.Context, bus dbusBus, adapterID string) (dbus.ObjectPath, error) {
	objects, err := managedObjects(ctx, bus)
	if err != nil {
		return "", err
	}
	var powered, unpowered []dbus.ObjectPath
	for path, ifaces := range objects {
		if _, ok := ifaces[adapterIface]; !ok {
			continue
		}
		base := strings.TrimPrefix(string(path), "/org/bluez/")
		if adapterID != "" {
			if base == adapterID {
				return path, nil
			}
			continue
		}
		if adapterPoweredIn(ifaces) {
			powered = append(powered, path)
		} else {
			unpowered = append(unpowered, path)
		}
	}
	sort.Slice(powered, func(i, j int) bool { return powered[i] < powered[j] })
	sort.Slice(unpowered, func(i, j int) bool { return unpowered[i] < unpowered[j] })
	if len(powered) > 0 {
		return powered[0], nil
	}
	if len(unpowered) > 0 {
		return unpowered[0], nil
	}
	return "", fmt.Errorf("%w (wanted %q)", ErrNoAdapter, adapterID)
}

func adapterPoweredIn(ifaces map[string]map[string]dbus.Variant) bool {
	props, ok := ifaces[adapterIface]
	if !ok {
		return false
	}
	powered, ok := variantBool(props["Powered"])
	return ok && powered
}

// ensurePowered turns the adapter on if it is off. Under a healthy
// bluetoothd it is already powered; this is a convenience that mirrors
// go-ble bringing the device up.
func ensurePowered(ctx context.Context, bus dbusBus, adapterPath dbus.ObjectPath) error {
	obj := bus.object(bluezService, adapterPath)
	v, err := obj.getProp(ctx, adapterIface, "Powered")
	if err != nil {
		return fmt.Errorf("bluez: read adapter Powered: %w", err)
	}
	powered, ok := variantBool(v)
	if !ok {
		return fmt.Errorf("bluez: decode adapter Powered: got %T", v.Value())
	}
	if powered {
		return nil
	}
	if err := obj.setProp(ctx, adapterIface, "Powered", true); err != nil {
		// Sailfish often denies Adapter1.Powered writes (ConnMan owns
		// radio power). The D-Bus error body is frequently empty, which
		// used to log as "power on adapter:" with nothing after the colon.
		// Re-read: the adapter may already be coming up.
		if v2, e2 := obj.getProp(ctx, adapterIface, "Powered"); e2 == nil {
			if nowOn, ok := variantBool(v2); ok && nowOn {
				return nil
			}
		}
		return &AdapterOffError{Cause: err}
	}
	return nil
}

// dbusDetail keeps the BlueZ error name when the message body is empty.
func dbusDetail(err error) string {
	if err == nil {
		return ""
	}
	if name, msg := dbusErrorParts(err); name != "" || msg != "" {
		if name != "" && msg != "" && msg != name {
			return name + ": " + msg
		}
		if name != "" {
			return name
		}
		return msg
	}
	if s := err.Error(); s != "" {
		return s
	}
	return fmt.Sprintf("%T", err)
}

// DBusErrorName returns the D-Bus error name wrapped in err, or "".
func DBusErrorName(err error) string {
	name, _ := dbusErrorParts(err)
	return name
}

func dbusErrorParts(err error) (name, msg string) {
	var dberr dbus.Error
	if errors.As(err, &dberr) {
		return dberr.Name, dberr.Error()
	}
	var ptr *dbus.Error
	if errors.As(err, &ptr) && ptr != nil {
		return ptr.Name, ptr.Error()
	}
	return "", ""
}

func adapterIsDiscovering(ctx context.Context, bus dbusBus, adapterPath dbus.ObjectPath) (bool, error) {
	v, err := bus.object(bluezService, adapterPath).getProp(ctx, adapterIface, "Discovering")
	if err != nil {
		return false, fmt.Errorf("bluez: read adapter Discovering: %w", err)
	}
	discovering, ok := variantBool(v)
	if !ok {
		return false, fmt.Errorf("bluez: decode adapter Discovering: got %T", v.Value())
	}
	return discovering, nil
}

func setDiscoveryFilter(ctx context.Context, bus dbusBus, adapterPath dbus.ObjectPath) error {
	filter := map[string]dbus.Variant{
		"Transport": dbus.MakeVariant("le"),
		// DuplicateData=true asks BlueZ to emit RSSI updates on every
		// advertisement instead of collapsing them. Presence polling needs
		// those updates; the default (false) leaves a stale RSSI on a
		// cached device and looks like the car is still nearby.
		"DuplicateData": dbus.MakeVariant(true),
	}
	_, err := bus.object(bluezService, adapterPath).call(ctx, adapterIface+".SetDiscoveryFilter", filter)
	return err
}

func startDiscovery(ctx context.Context, bus dbusBus, adapterPath dbus.ObjectPath) error {
	_, err := bus.object(bluezService, adapterPath).call(ctx, adapterIface+".StartDiscovery")
	if err != nil && isDiscoveryInProgress(err) {
		// Another caller (typically presenceLoop's Watcher) already holds
		// discovery open. Treat as success so manual commands don't fight
		// the phone-key scanner.
		return nil
	}
	return err
}

// isDiscoveryInProgress reports whether err is BlueZ's "discovery already
// active" condition, which is benign when two code paths share one adapter.
func isDiscoveryInProgress(err error) bool {
	return DBusErrorName(err) == "org.bluez.Error.InProgress"
}

func stopDiscovery(ctx context.Context, bus dbusBus, adapterPath dbus.ObjectPath) {
	_, err := bus.object(bluezService, adapterPath).call(ctx, adapterIface+".StopDiscovery")
	if err != nil {
		bus.logf("stop discovery failed adapter=%s: %s", adapterPath, dbusDetail(err))
	}
}

// findBeacon inspects the current object tree for a device advertising the
// target local name. Returns (nil, nil) when no match is present yet.
func findBeacon(ctx context.Context, bus dbusBus, adapterPath dbus.ObjectPath, name string) (*ScanResult, error) {
	objects, err := managedObjects(ctx, bus)
	if err != nil {
		return nil, err
	}
	prefix := string(adapterPath) + "/dev_"
	for path, ifaces := range objects {
		dev, ok := ifaces[deviceIface]
		if !ok || !strings.HasPrefix(string(path), prefix) {
			continue
		}
		devName, ok := advertisedName(dev, name)
		if !ok || devName != name {
			continue
		}
		result := &ScanResult{Path: path, LocalName: devName}
		if rssi, ok := variantInt16(dev["RSSI"]); ok {
			result.RSSI = rssi
			result.HasRSSI = true
		}
		return result, nil
	}
	return nil, nil
}
