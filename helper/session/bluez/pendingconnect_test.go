package bluez

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/godbus/dbus"
)

func passiveWatcher(t *testing.T, bus *fakeBluez) *Watcher {
	t.Helper()
	vin := "5YJ3E1EA0PF000000"
	bus.dev = &fakeDevice{path: bus.devPath(), name: vehicleBeaconName(vin), rssi: -60}
	bus.deviceVisible = true
	w, err := newWatcher(context.Background(), bus, "", vin)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { w.Stop(context.Background()) })
	w.SetPassive(true)
	return w
}

func waitFor(t *testing.T, what string, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(5 * time.Millisecond)
	}
}

func shortWait(w *Watcher, d time.Duration) (*ScanResult, error) {
	ctx, cancel := context.WithTimeout(context.Background(), d)
	defer cancel()
	return w.Wait(ctx)
}

// Passive mode stops discovery, keeps Device1.Connect pending and hands the
// resulting link to presence as an AutoConnected result.
func TestPassiveWatcherKeepsConnectPendingAndDeliversTheLink(t *testing.T) {
	bus := newFakeBluez()
	block := make(chan struct{})
	bus.connectBlock = block
	w := passiveWatcher(t, bus)

	if res, err := shortWait(w, 100*time.Millisecond); err != nil || res != nil {
		t.Fatalf("Wait while pending = %+v, %v", res, err)
	}
	var discovering bool
	var connects int
	bus.locked(func() { discovering, connects = bus.discovering, countCalls(bus.calls, deviceIface+".Connect") })
	if discovering {
		t.Fatal("passive mode must stop continuous discovery")
	}
	if connects != 1 {
		t.Fatalf("Device1.Connect calls while pending = %d, want 1", connects)
	}

	close(block) // the vehicle shows up
	res, err := shortWait(w, time.Second)
	if err != nil || res == nil || !res.AutoConnected || !res.HasRSSI || res.Path != bus.devPath() {
		t.Fatalf("pending link not delivered: %+v, %v", res, err)
	}
}

// A link reported by BlueZ while the connect is pending is delivered too.
func TestPassiveWatcherDeliversConnectedSignal(t *testing.T) {
	bus := newFakeBluez()
	bus.connectBlock = make(chan struct{})
	w := passiveWatcher(t, bus)
	_, _ = shortWait(w, 50*time.Millisecond)
	bus.emitSignal(&dbus.Signal{
		Name: propsIface + ".PropertiesChanged",
		Path: bus.devPath(),
		Body: []interface{}{deviceIface, map[string]dbus.Variant{"Connected": dbus.MakeVariant(true)}, []string{}},
	})
	res, err := shortWait(w, time.Second)
	if err != nil || res == nil || !res.AutoConnected {
		t.Fatalf("Connected signal not delivered: %+v, %v", res, err)
	}
}

// Presence pauses the watcher before connecting itself: the pending attempt
// is cancelled and aborted in bluetoothd, and leaving passive mode resumes
// discovery.
func TestPausingAbortsThePendingConnect(t *testing.T) {
	bus := newFakeBluez()
	bus.connectBlock = make(chan struct{})
	w := passiveWatcher(t, bus)
	_, _ = shortWait(w, 50*time.Millisecond)
	waitFor(t, "pending connect", func() bool { return w.connectInFlight.Load() != connectNone })

	w.Pause(context.Background())
	var disconnects int
	bus.locked(func() { disconnects = countCalls(bus.calls, deviceIface+".Disconnect") })
	if disconnects != 1 {
		t.Fatalf("Device1.Disconnect calls after pausing a pending connect = %d, want 1", disconnects)
	}

	w.SetPassive(false)
	w.Resume()
	_, _ = shortWait(w, 50*time.Millisecond)
	var discovering bool
	bus.locked(func() { discovering = bus.discovering })
	if !discovering {
		t.Fatal("leaving passive mode must resume discovery")
	}
}

// Pausing must not tear down a link that came up just before.
func TestPausingKeepsALinkThatAlreadyCameUp(t *testing.T) {
	bus := newFakeBluez()
	block := make(chan struct{})
	bus.connectBlock = block
	w := passiveWatcher(t, bus)
	_, _ = shortWait(w, 50*time.Millisecond)
	waitFor(t, "pending connect", func() bool { return w.connectInFlight.Load() != connectNone })
	bus.locked(func() { bus.connected = true }) // link up, reply not yet seen
	w.Pause(context.Background())
	var disconnects int
	bus.locked(func() { disconnects = countCalls(bus.calls, deviceIface+".Disconnect") })
	if disconnects != 0 {
		t.Fatal("pausing disconnected a live link")
	}
	close(block)
}

func TestPendingConnectFallsBackToDiscoveryWhenItKeepsFailing(t *testing.T) {
	retry := pendingConnectRetry
	pendingConnectRetry = time.Millisecond
	defer func() { pendingConnectRetry = retry }()

	bus := newFakeBluez()
	bus.connectErr = dbus.Error{Name: "org.bluez.Error.Failed", Body: []interface{}{"le-connection-abort-by-local"}}
	w := passiveWatcher(t, bus)
	waitFor(t, "fallback to discovery", func() bool {
		_, _ = shortWait(w, 20*time.Millisecond)
		var discovering bool
		bus.locked(func() { discovering = bus.discovering })
		return discovering
	})
	var connects int
	bus.locked(func() { connects = countCalls(bus.calls, deviceIface+".Connect") })
	if connects != pendingConnectMaxFast {
		t.Fatalf("Device1.Connect attempts before falling back = %d, want %d", connects, pendingConnectMaxFast)
	}

	// A later successful connection re-enables passive mode.
	bus.locked(func() { bus.connectErr = nil; bus.connectBlock = make(chan struct{}) })
	w.ClearPassiveFailure()
	_, _ = shortWait(w, 50*time.Millisecond)
	waitFor(t, "pending connect again", func() bool { return w.connectInFlight.Load() != connectNone })
}

// A link the vehicle dropped must not be "disconnected" again.
func TestCloseSkipsDisconnectAfterRemoteDrop(t *testing.T) {
	bus := newFakeBluez()
	c := newTestConnection(bus)
	c.handleDeviceSignal(&dbus.Signal{Body: []interface{}{
		deviceIface, map[string]dbus.Variant{"Connected": dbus.MakeVariant(false)}, []string{},
	}})
	if !c.RemoteDropped() {
		t.Fatal("Connected=false must mark the link remotely dropped")
	}
	c.Close()
	if n := countCalls(bus.calls, deviceIface+".Disconnect"); n != 0 {
		t.Fatalf("Device1.Disconnect called %d times after a remote drop", n)
	}
	live := newTestConnection(bus)
	live.Close()
	if n := countCalls(bus.calls, deviceIface+".Disconnect"); n != 1 {
		t.Fatalf("explicit Close: Device1.Disconnect called %d times, want 1", n)
	}
}

func TestConnectAdoptsAnAlreadyConnectedLink(t *testing.T) {
	bus := newFakeBluez()
	vin := "5YJ3E1EA0PF000000"
	bus.dev = &fakeDevice{path: bus.devPath(), name: vehicleBeaconName(vin)}
	bus.deviceVisible, bus.servicesResolved, bus.gattReady = true, true, true
	bus.connected = true
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	cc, err := connect(ctx, bus, "hci0", vin, &ScanResult{Path: bus.devPath(), HasRSSI: true, AutoConnected: true})
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer cc.Close()
	if n := countCalls(bus.calls, deviceIface+".Disconnect"); n != 0 {
		t.Fatalf("adopting the link called Device1.Disconnect %d times", n)
	}
	if n := countCalls(bus.calls, adapterIface+".StopDiscovery"); n != 0 {
		t.Fatalf("adopting the link touched discovery %d times", n)
	}
	if n := countCalls(bus.calls, deviceIface+".Connect"); n != 0 {
		t.Fatalf("adopting the link called Device1.Connect %d times (InProgress race)", n)
	}
}

// An adopted link that drops before its services resolve must fail at once,
// not after the connect deadline, and must not fall back to Device1.Connect:
// the watcher's pending connect brings the link back (field log, 0.4.0-3).
func TestConnectFailsFastWhenAdoptedLinkDrops(t *testing.T) {
	bus := newFakeBluez()
	vin := "5YJ3E1EA0PF000000"
	bus.dev = &fakeDevice{path: bus.devPath(), name: vehicleBeaconName(vin)}
	bus.deviceVisible, bus.gattReady = true, true
	bus.connected = true
	bus.dropAfterConnectedReads = 1 // the adoption check sees the link, then it drops
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	started := time.Now()
	_, err := connect(ctx, bus, "hci0", vin, &ScanResult{Path: bus.devPath(), HasRSSI: true, AutoConnected: true})
	if !errors.Is(err, ErrLinkLost) {
		t.Fatalf("connect error = %v, want ErrLinkLost", err)
	}
	if elapsed := time.Since(started); elapsed > time.Second {
		t.Fatalf("dropped link detected after %s, want well under the deadline", elapsed)
	}
	if n := countCalls(bus.calls, deviceIface+".Connect"); n != 0 {
		t.Fatalf("dropped adopted link retried with Device1.Connect %d times", n)
	}
}

// With bluetoothd -E the pending connect goes by address through
// Adapter1.ConnectDevice and never touches Device1.Connect.
func TestPendingConnectByAddress(t *testing.T) {
	bus := newFakeBluez()
	bus.connectDeviceMode = "on"
	block := make(chan struct{})
	bus.connectBlock = block
	w := passiveWatcher(t, bus)
	if !w.CanConnectByAddress() {
		t.Fatal("ConnectDevice in introspection and a known vehicle must allow passive mode")
	}
	if res, err := shortWait(w, 100*time.Millisecond); err != nil || res != nil {
		t.Fatalf("Wait while pending = %+v, %v", res, err)
	}
	waitFor(t, "ConnectDevice pending", func() bool { return w.connectInFlight.Load() == connectViaAdapter })
	close(block)
	res, err := shortWait(w, time.Second)
	if err != nil || res == nil || !res.AutoConnected || res.Path != bus.devPath() {
		t.Fatalf("link not delivered: %+v, %v", res, err)
	}
	var cd, dc int
	bus.locked(func() {
		cd, dc = countCalls(bus.calls, adapterIface+".ConnectDevice"), countCalls(bus.calls, deviceIface+".Connect")
	})
	if cd != 1 || dc != 0 {
		t.Fatalf("ConnectDevice=%d Device1.Connect=%d, want 1 and 0", cd, dc)
	}
}

// bluetoothd cannot abandon a ConnectDevice attempt; pausing must not send
// Device1.Disconnect for it.
func TestPausingLeavesConnectDeviceToBluetoothd(t *testing.T) {
	bus := newFakeBluez()
	bus.connectDeviceMode = "on"
	bus.connectBlock = make(chan struct{})
	w := passiveWatcher(t, bus)
	_, _ = shortWait(w, 50*time.Millisecond)
	waitFor(t, "ConnectDevice pending", func() bool { return w.connectInFlight.Load() != connectNone })
	w.Pause(context.Background())
	var disconnects int
	bus.locked(func() { disconnects = countCalls(bus.calls, deviceIface+".Disconnect") })
	if disconnects != 0 {
		t.Fatalf("Device1.Disconnect after pausing ConnectDevice = %d, want 0", disconnects)
	}
}

// Fast failures back off and only fall back to discovery after the longer
// ConnectDevice limit.
func TestConnectDeviceFastFailuresBackOffThenFallBack(t *testing.T) {
	retry, maxCD := pendingConnectRetry, pendingConnectMaxFastCD
	pendingConnectRetry, pendingConnectMaxFastCD = time.Millisecond, 4
	defer func() { pendingConnectRetry, pendingConnectMaxFastCD = retry, maxCD }()

	bus := newFakeBluez()
	bus.connectDeviceMode = "on"
	bus.connectDeviceErr = dbus.Error{Name: "org.bluez.Failed"}
	w := passiveWatcher(t, bus)
	waitFor(t, "fallback to discovery", func() bool {
		_, _ = shortWait(w, 20*time.Millisecond)
		var discovering bool
		bus.locked(func() { discovering = bus.discovering })
		return discovering
	})
	var cd, dc int
	bus.locked(func() {
		cd, dc = countCalls(bus.calls, adapterIface+".ConnectDevice"), countCalls(bus.calls, deviceIface+".Connect")
	})
	if cd != 4 || dc != 0 {
		t.Fatalf("ConnectDevice=%d Device1.Connect=%d before fallback, want 4 and 0", cd, dc)
	}
}

// A ConnectDevice that turns out to be missing switches to Device1.Connect.
func TestConnectDeviceUnknownMethodSwitchesToDevice1(t *testing.T) {
	bus := newFakeBluez()
	bus.connectBlock = make(chan struct{})
	w := passiveWatcher(t, bus)
	w.connectByAddress.Store(cdUnknown) // probe inconclusive
	if w.CanConnectByAddress() {
		t.Fatal("unknown ConnectDevice support must not arm passive mode on its own")
	}
	_, _ = shortWait(w, 50*time.Millisecond)
	waitFor(t, "Device1.Connect pending", func() bool {
		var n int
		bus.locked(func() { n = countCalls(bus.calls, deviceIface+".Connect") })
		return n == 1
	})
	if w.connectByAddress.Load() != cdUnavailable {
		t.Fatal("UnknownMethod must mark ConnectDevice unavailable")
	}
}

func TestDeviceAddress(t *testing.T) {
	if got := deviceAddress("/org/bluez/hci1/dev_C0_FF_EE_12_34_56"); got != "C0:FF:EE:12:34:56" {
		t.Fatalf("deviceAddress = %q", got)
	}
	if got := deviceAddress("/org/bluez/hci1"); got != "" {
		t.Fatalf("adapter path gave %q", got)
	}
}

// A saved address lets passive mode keep a ConnectDevice pending while BlueZ
// holds no object for the vehicle (after a restart, or after BlueZ removed
// it), instead of scanning until the vehicle is seen again.
func TestSeedVehicleStartsConnectDeviceWithoutObject(t *testing.T) {
	bus := newFakeBluez()
	bus.connectDeviceMode = "on"
	block := make(chan struct{})
	bus.connectBlock = block
	w, err := newWatcher(context.Background(), bus, "", "5YJ3E1EA0PF000000")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { w.Stop(context.Background()) })
	if w.CanConnectByAddress() {
		t.Fatal("passive mode allowed before the vehicle is known")
	}
	if !w.SeedVehicle("AA:BB:CC:DD:EE:FF", "public") {
		t.Fatal("SeedVehicle refused a valid address with ConnectDevice available")
	}
	if w.SeedVehicle("11:22:33:44:55:66", "public") {
		t.Fatal("SeedVehicle replaced an already known vehicle")
	}
	if !w.CanConnectByAddress() {
		t.Fatal("a restored address must allow passive mode")
	}
	if addr, typ := w.VehicleAddress(); addr != "AA:BB:CC:DD:EE:FF" || typ != "public" {
		t.Fatalf("VehicleAddress = %q %q", addr, typ)
	}
	w.SetPassive(true)
	_, _ = shortWait(w, 50*time.Millisecond)
	waitFor(t, "ConnectDevice pending", func() bool { return w.connectInFlight.Load() == connectViaAdapter })
	close(block)
	res, err := shortWait(w, time.Second)
	if err != nil || res == nil || !res.AutoConnected || res.Path != bus.devPath() {
		t.Fatalf("link not delivered: %+v, %v", res, err)
	}
}

// Without ConnectDevice a restored address is useless (Device1.Connect needs
// the object), so it is not taken.
func TestSeedVehicleNeedsConnectDevice(t *testing.T) {
	bus := newFakeBluez()
	w, err := newWatcher(context.Background(), bus, "", "5YJ3E1EA0PF000000")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { w.Stop(context.Background()) })
	if w.SeedVehicle("AA:BB:CC:DD:EE:FF", "public") {
		t.Fatal("SeedVehicle took an address without ConnectDevice")
	}
	if addr, _ := w.VehicleAddress(); addr != "" {
		t.Fatalf("VehicleAddress = %q, want empty", addr)
	}
}

// After a GATT connection BlueZ replaces Name with the vehicle's GAP Device
// Name (its user-set name). The watcher must keep the vehicle: forgetting it
// stopped the pending connect and the saved address (field capture, 0.4.0-5).
func TestVehicleKeptWhenBlueZRenamesIt(t *testing.T) {
	bus := newFakeBluez()
	bus.connectDeviceMode = "on"
	bus.connectBlock = make(chan struct{})
	w := passiveWatcher(t, bus)
	_, _ = shortWait(w, 50*time.Millisecond)
	bus.emitSignal(&dbus.Signal{
		Name: propsIface + ".PropertiesChanged",
		Path: bus.devPath(),
		Body: []interface{}{deviceIface, map[string]dbus.Variant{
			"Name": dbus.MakeVariant("\U0001F511 Teresa"), "Alias": dbus.MakeVariant("\U0001F511 Teresa"),
		}, []string{}},
	})
	// The rename travels through the signal goroutine; give it time.
	time.Sleep(50 * time.Millisecond)
	if addr, _ := w.VehicleAddress(); addr != "AA:BB:CC:DD:EE:FF" {
		t.Fatalf("vehicle forgotten after rename: address %q", addr)
	}
	if !w.CanConnectByAddress() {
		t.Fatal("passive mode lost after rename")
	}
}

// A link from the pending connect that is already gone when presence picks
// it up goes back to the watcher: no Device1.Connect, which fails while
// bluetoothd still runs the ConnectDevice (field log, 0.4.0-5).
func TestConnectLeavesAGoneAutoLinkToTheWatcher(t *testing.T) {
	bus := newFakeBluez()
	vin := "5YJ3E1EA0PF000000"
	bus.dev = &fakeDevice{path: bus.devPath(), name: vehicleBeaconName(vin)}
	bus.deviceVisible, bus.servicesResolved, bus.gattReady = true, true, true
	bus.connected = false
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	started := time.Now()
	_, err := connect(ctx, bus, "hci0", vin, &ScanResult{Path: bus.devPath(), HasRSSI: true, AutoConnected: true})
	if !errors.Is(err, ErrLinkLost) {
		t.Fatalf("connect error = %v, want ErrLinkLost", err)
	}
	if elapsed := time.Since(started); elapsed > time.Second {
		t.Fatalf("took %s", elapsed)
	}
	var dc int
	bus.locked(func() { dc = countCalls(bus.calls, deviceIface+".Connect") })
	if dc != 0 {
		t.Fatalf("Device1.Connect called %d times", dc)
	}
}

// ConnectDevice refuses an address BlueZ still holds an object for; that
// attempt must go through Device1.Connect rather than count as a failure
// that eventually ends passive mode.
func TestConnectDeviceAlreadyExistsUsesDeviceConnect(t *testing.T) {
	bus := newFakeBluez()
	bus.connectDeviceMode = "on"
	bus.connectDeviceErr = dbus.Error{Name: "org.bluez.Error.AlreadyExists"}
	w := passiveWatcher(t, bus)
	res, err := shortWait(w, time.Second)
	if err != nil || res == nil || !res.AutoConnected {
		t.Fatalf("link not delivered: %+v, %v", res, err)
	}
	var cd, dc int
	bus.locked(func() {
		cd, dc = countCalls(bus.calls, adapterIface+".ConnectDevice"), countCalls(bus.calls, deviceIface+".Connect")
	})
	if cd != 1 || dc != 1 {
		t.Fatalf("ConnectDevice=%d Device1.Connect=%d, want 1 and 1", cd, dc)
	}
	if !w.CanConnectByAddress() {
		t.Fatal("AlreadyExists proves ConnectDevice exists; it must stay the default")
	}
}

// A link from the pending connect that presence does not take at once (it is
// backing off after failures) is held, not reissued: field logs (0.5.1)
// showed the watcher re-reporting the same link every ~3 ms for as long as it
// stayed up. While held it is refreshed so presence can take it later, and a
// new ConnectDevice goes out once it drops.
func TestPendingConnectHoldsALinkPresenceHasNotTaken(t *testing.T) {
	refresh := linkHoldRefresh
	linkHoldRefresh = 20 * time.Millisecond
	// Restored after the watcher stops (cleanups run last-in first-out).
	t.Cleanup(func() { linkHoldRefresh = refresh })
	bus := newFakeBluez()
	bus.connectDeviceMode = "on"
	w := passiveWatcher(t, bus)

	// Presence ignores every result, as the discovery loop does while
	// Rust's retry backoff runs.
	results := 0
	deadline := time.Now().Add(300 * time.Millisecond)
	for time.Now().Before(deadline) {
		if res, err := shortWait(w, 50*time.Millisecond); err != nil {
			t.Fatal(err)
		} else if res != nil && res.AutoConnected {
			results++
		}
	}
	var connects, reads int
	bus.locked(func() {
		connects = countCalls(bus.calls, adapterIface+".ConnectDevice")
		reads = bus.connectedReads
	})
	if connects != 1 {
		t.Fatalf("ConnectDevice calls while the link stayed up = %d, want 1", connects)
	}
	if results < 3 || results > 40 {
		t.Fatalf("held link reported %d times in 300ms, want a refresh every ~20ms", results)
	}
	if reads > 40 {
		t.Fatalf("Connected read %d times in 300ms: the watcher spins on a held link", reads)
	}

}

// A held link that drops is followed by a new ConnectDevice at once, on the
// Connected=false signal rather than the next refresh.
func TestPendingConnectReissuesWhenAHeldLinkDrops(t *testing.T) {
	refresh := linkHoldRefresh
	linkHoldRefresh = time.Hour
	// Restored after the watcher stops (cleanups run last-in first-out).
	t.Cleanup(func() { linkHoldRefresh = refresh })
	bus := newFakeBluez()
	bus.connectDeviceMode = "on"
	w := passiveWatcher(t, bus)
	if res, err := shortWait(w, time.Second); err != nil || res == nil || !res.AutoConnected {
		t.Fatalf("link not delivered: %+v, %v", res, err)
	}

	bus.locked(func() { bus.connected = false })
	bus.emitSignal(&dbus.Signal{
		Name: propsIface + ".PropertiesChanged",
		Path: bus.devPath(),
		Body: []interface{}{deviceIface, map[string]dbus.Variant{"Connected": dbus.MakeVariant(false)}, []string{}},
	})
	waitFor(t, "ConnectDevice after the link dropped", func() bool {
		_, _ = shortWait(w, 10*time.Millisecond)
		var n int
		bus.locked(func() { n = countCalls(bus.calls, adapterIface+".ConnectDevice") })
		return n == 2
	})
}
