package bluez

import (
	"context"
	"errors"
	"fmt"
	"sync"

	"github.com/godbus/dbus"
)

// fakeBluez is an in-memory stand-in for the org.bluez service. It
// implements enough of the D-Bus surface (via dbusBus/dbusCaller) for the
// transport logic to be unit-tested without a system bus: method calls are
// dispatched by name against a small device/state model, and tests can pump
// PropertiesChanged signals (e.g. GATT notification Values) to subscribers.
type fakeBluez struct {
	// mu serializes method calls and property access, which background
	// goroutines (the watcher's pending connect) make concurrently. Tests
	// read fields through locked() while such goroutines may run.
	mu sync.Mutex
	// connectBlock, when set, keeps Device1.Connect pending until it is
	// closed (then the device connects) or the caller's context ends.
	connectBlock chan struct{}
	// connectDeviceMode selects Adapter1.ConnectDevice behaviour: "" means
	// bluetoothd without -E (UnknownMethod, not in introspection).
	connectDeviceMode string
	// connectDeviceErr, when set, is ConnectDevice's reply.
	connectDeviceErr error

	adapterID              string
	powered                bool
	discovering            bool
	stopDiscoveryPolls     int
	rejectDiscoveryConnect bool
	mtu                    uint16

	dev              *fakeDevice
	deviceVisible    bool // device present in GetManagedObjects (turn on after discovery)
	deviceAppearCall int  // 0 = ignore; when >0, include dev after this many GetManagedObjects calls
	managedCalls     int
	servicesResolved bool
	connected        bool
	// dropAfterConnectedReads, when >0, makes Connected read false after
	// that many reads: a link that drops while services are resolving.
	dropAfterConnectedReads int
	connectedReads          int
	gattReady               bool
	startedNotify           bool
	stoppedNotify           bool
	failLargeWrites         bool  // fail WriteValue when the chunk exceeds 20 bytes (ATT MTU 23)
	startDiscoveryErr       error // when set, StartDiscovery returns this error
	rejectCancelledStop     bool  // model D-Bus rejecting a StopDiscovery with an expired context
	connectErr              error // when set, Device1.Connect returns this error
	setPoweredErr           error // when set, Properties.Set(Powered) returns this error
	// extraAdapters are additional Adapter1 objects keyed by id ("hci1").
	// The value is the Powered flag. Used to test powered-adapter preference.
	extraAdapters map[string]bool
	autoConnect   bool
	trusted       bool

	writes       [][]byte
	calls        []string
	subscribers  []chan *dbus.Signal
	matches      int
	removedMatch bool
	// rules holds the currently registered match rules, keyed by their
	// printed options, so tests can check what the process subscribes to.
	rules            map[string]int
	discoveringReads int
	log              Logger
}

func (f *fakeBluez) logf(format string, args ...interface{}) { f.log.logf(format, args...) }

type fakeDevice struct {
	path     dbus.ObjectPath
	name     string
	rssi     int16
	omitRSSI bool // when true, RSSI property is absent (BlueZ cache after ads stop)
}

func newFakeBluez() *fakeBluez {
	return &fakeBluez{
		adapterID: "hci0",
		powered:   true,
	}
}

func (f *fakeBluez) object(dest string, path dbus.ObjectPath) dbusCaller {
	return &fakeCaller{b: f, path: path}
}

func (f *fakeBluez) subscribeSignals(ch chan *dbus.Signal) {
	f.subscribers = append(f.subscribers, ch)
}

func (f *fakeBluez) unsubscribeSignals(ch chan *dbus.Signal) {
	for i, subscribed := range f.subscribers {
		if subscribed == ch {
			f.subscribers = append(f.subscribers[:i], f.subscribers[i+1:]...)
			return
		}
	}
}

func (f *fakeBluez) emitSignal(sig *dbus.Signal) {
	for _, ch := range f.subscribers {
		ch <- sig
	}
}

func (f *fakeBluez) addMatch(options ...dbus.MatchOption) error {
	f.matches++
	if f.rules == nil {
		f.rules = make(map[string]int)
	}
	f.rules[fmt.Sprint(options)]++
	return nil
}
func (f *fakeBluez) removeMatch(options ...dbus.MatchOption) error {
	f.removedMatch = true
	key := fmt.Sprint(options)
	if f.rules[key] > 0 {
		f.rules[key]--
		if f.rules[key] == 0 {
			delete(f.rules, key)
		}
	}
	return nil
}

// notify simulates an org.bluez GattCharacteristic1 PropertiesChanged signal
// carrying a notification Value.
func (f *fakeBluez) notify(path dbus.ObjectPath, value []byte) {
	f.emitSignal(&dbus.Signal{
		Name: propsIface + ".PropertiesChanged",
		Path: path,
		Body: []interface{}{
			gattChrIface,
			map[string]dbus.Variant{"Value": dbus.MakeVariant(value)},
			[]string{},
		},
	})
}

// devPath returns the device object path used by default fixtures.
func (f *fakeBluez) devPath() dbus.ObjectPath {
	if f.dev != nil {
		return f.dev.path
	}
	return dbus.ObjectPath("/org/bluez/" + f.adapterID + "/dev_AA_BB_CC_DD_EE_FF")
}

// svcPath/txPath/rxPath derive the GATT paths under the device path, matching
// how a real BlueZ object tree nests service/characteristic objects.
func (f *fakeBluez) svcPath() dbus.ObjectPath {
	return dbus.ObjectPath(string(f.devPath()) + "/service0021")
}

func (f *fakeBluez) txPath() dbus.ObjectPath {
	return dbus.ObjectPath(string(f.svcPath()) + "/char0021")
}

func (f *fakeBluez) rxPath() dbus.ObjectPath {
	return dbus.ObjectPath(string(f.svcPath()) + "/char0022")
}

// managedObjects builds an object tree reflecting the fake's current state.
func (f *fakeBluez) managedObjects() map[dbus.ObjectPath]map[string]map[string]dbus.Variant {
	f.managedCalls++
	m := map[dbus.ObjectPath]map[string]map[string]dbus.Variant{
		dbus.ObjectPath("/org/bluez/" + f.adapterID): {
			adapterIface: {
				"Powered":     dbus.MakeVariant(f.powered),
				"Discovering": dbus.MakeVariant(f.discovering),
			},
		},
	}
	for id, powered := range f.extraAdapters {
		m[dbus.ObjectPath("/org/bluez/"+id)] = map[string]map[string]dbus.Variant{
			adapterIface: {
				"Powered":     dbus.MakeVariant(powered),
				"Discovering": dbus.MakeVariant(false),
			},
		}
	}
	visible := f.deviceVisible
	if f.deviceAppearCall > 0 && f.managedCalls >= f.deviceAppearCall {
		visible = true
	}
	if f.dev != nil && visible {
		props := map[string]dbus.Variant{
			"Name":             dbus.MakeVariant(f.dev.name),
			"Connected":        dbus.MakeVariant(f.connected),
			"ServicesResolved": dbus.MakeVariant(f.servicesResolved),
			"Trusted":          dbus.MakeVariant(f.trusted),
			"AutoConnect":      dbus.MakeVariant(f.autoConnect),
		}
		if !f.dev.omitRSSI {
			props["RSSI"] = dbus.MakeVariant(f.dev.rssi)
		}
		m[f.dev.path] = map[string]map[string]dbus.Variant{
			deviceIface: props,
		}
		if f.gattReady {
			svc := f.svcPath()
			m[svc] = map[string]map[string]dbus.Variant{
				gattSvcIface: {"UUID": dbus.MakeVariant(vehicleServiceUUID)},
			}
			m[f.txPath()] = map[string]map[string]dbus.Variant{
				gattChrIface: {"UUID": dbus.MakeVariant(toVehicleUUID)},
			}
			m[f.rxPath()] = map[string]map[string]dbus.Variant{
				gattChrIface: {"UUID": dbus.MakeVariant(fromVehicleUUID)},
			}
		}
	}
	return m
}

// fakeCaller dispatches method calls against the fake's state model.
type fakeCaller struct {
	b    *fakeBluez
	path dbus.ObjectPath
}

// locked runs fn with the fake's lock held.
func (f *fakeBluez) locked(fn func()) {
	f.mu.Lock()
	defer f.mu.Unlock()
	fn()
}

func (fc *fakeCaller) call(ctx context.Context, method string, args ...interface{}) ([]interface{}, error) {
	fc.b.mu.Lock()
	defer fc.b.mu.Unlock()
	if method == adapterIface+".ConnectDevice" && fc.b.connectDeviceMode != "" && fc.b.connectDeviceErr == nil && fc.b.connectBlock != nil {
		block := fc.b.connectBlock
		fc.b.calls = append(fc.b.calls, method)
		fc.b.mu.Unlock()
		select {
		case <-block:
			fc.b.mu.Lock()
			fc.b.connected = true
			return []interface{}{fc.b.devPath()}, nil
		case <-ctx.Done():
			fc.b.mu.Lock()
			return nil, ctx.Err()
		}
	}
	if method == deviceIface+".Connect" && fc.b.connectBlock != nil {
		block := fc.b.connectBlock
		fc.b.calls = append(fc.b.calls, method)
		fc.b.mu.Unlock()
		select {
		case <-block:
			fc.b.mu.Lock()
			fc.b.connected = true
			return nil, nil
		case <-ctx.Done():
			fc.b.mu.Lock()
			return nil, ctx.Err()
		}
	}
	fc.b.calls = append(fc.b.calls, method)
	switch method {
	case introspectIface + ".Introspect":
		xml := `<node><interface name="org.bluez.Adapter1"><method name="StartDiscovery"></method>`
		if fc.b.connectDeviceMode != "" {
			xml += `<method name="ConnectDevice"><arg name="properties" type="a{sv}" direction="in"/></method>`
		}
		return []interface{}{xml + `</interface></node>`}, nil
	case adapterIface + ".ConnectDevice":
		if fc.b.connectDeviceMode == "" {
			return nil, dbus.Error{Name: "org.freedesktop.DBus.Error.UnknownMethod"}
		}
		if fc.b.connectDeviceErr != nil {
			return nil, fc.b.connectDeviceErr
		}
		fc.b.connected = true
		return []interface{}{fc.b.devPath()}, nil
	case objMgrIface + ".GetManagedObjects":
		return []interface{}{fc.b.managedObjects()}, nil
	case adapterIface + ".SetDiscoveryFilter":
		return nil, nil
	case adapterIface + ".StartDiscovery":
		if fc.b.startDiscoveryErr != nil {
			return nil, fc.b.startDiscoveryErr
		}
		if fc.b.discovering {
			return nil, dbus.Error{Name: "org.bluez.Error.InProgress"}
		}
		fc.b.discovering = true
		return nil, nil
	case adapterIface + ".StopDiscovery":
		if fc.b.rejectCancelledStop && ctx.Err() != nil {
			return nil, ctx.Err()
		}
		if fc.b.stopDiscoveryPolls == 0 {
			fc.b.discovering = false
		}
		return nil, nil
	case deviceIface + ".Connect":
		if fc.b.rejectDiscoveryConnect && fc.b.discovering {
			return nil, errors.New("scanner has not stopped")
		}
		if fc.b.connectErr != nil {
			return nil, fc.b.connectErr
		}
		if fc.b.dev == nil || !fc.b.deviceVisible {
			return nil, errors.New("org.bluez.Error.Failed: no such device")
		}
		fc.b.connected = true
		return nil, nil
	case deviceIface + ".Disconnect":
		fc.b.connected = false
		return nil, nil
	case gattChrIface + ".StartNotify":
		fc.b.startedNotify = true
		return nil, nil
	case gattChrIface + ".StopNotify":
		fc.b.stoppedNotify = true
		return nil, nil
	case gattChrIface + ".WriteValue":
		b, ok := args[0].([]byte)
		if !ok {
			return nil, errors.New("WriteValue: expected []byte argument")
		}
		// Real org.bluez signature is WriteValue(ay value, a{sv} options) -
		// a live BlueZ rejects anything else (e.g. a bare string) as a
		// signature mismatch. Enforcing the real shape here is what would
		// have caught that bug in this suite instead of only against
		// hardware.
		if _, ok := args[1].(map[string]dbus.Variant); !ok {
			return nil, fmt.Errorf("WriteValue: expected a{sv} options argument, got %T", args[1])
		}
		if fc.b.failLargeWrites && len(b) > defaultMTU-3 {
			return nil, errors.New("org.bluez.Error.Failed: attribute value too large")
		}
		fc.b.writes = append(fc.b.writes, append([]byte(nil), b...))
		return nil, nil
	}
	return nil, fmt.Errorf("unexpected D-Bus method %q", method)
}

func (fc *fakeCaller) getProp(ctx context.Context, iface, prop string) (dbus.Variant, error) {
	fc.b.mu.Lock()
	defer fc.b.mu.Unlock()
	switch prop {
	case "Powered":
		return dbus.MakeVariant(fc.b.powered), nil
	case "Discovering":
		fc.b.discoveringReads++
		if fc.b.stopDiscoveryPolls > 0 {
			fc.b.stopDiscoveryPolls--
			if fc.b.stopDiscoveryPolls == 0 {
				fc.b.discovering = false
			}
		}
		return dbus.MakeVariant(fc.b.discovering), nil
	case "MTU":
		if fc.b.mtu > 0 {
			return dbus.MakeVariant(fc.b.mtu), nil
		}
		return dbus.Variant{}, errors.New("MTU unavailable")
	case "Power":
		return dbus.Variant{}, fmt.Errorf("org.freedesktop.DBus.Error.InvalidArgs: No such property '%s'", prop)
	case "ServicesResolved":
		return dbus.MakeVariant(fc.b.servicesResolved), nil
	case "Connected":
		fc.b.connectedReads++
		if fc.b.dropAfterConnectedReads > 0 && fc.b.connectedReads > fc.b.dropAfterConnectedReads {
			fc.b.connected = false
		}
		return dbus.MakeVariant(fc.b.connected), nil
	case "RSSI":
		if fc.b.dev != nil && !fc.b.dev.omitRSSI {
			return dbus.MakeVariant(fc.b.dev.rssi), nil
		}
		return dbus.Variant{}, errors.New("RSSI unavailable")
	case "Trusted":
		return dbus.MakeVariant(fc.b.trusted), nil
	case "AutoConnect":
		return dbus.MakeVariant(fc.b.autoConnect), nil
	case "AddressType":
		return dbus.MakeVariant("public"), nil
	}
	return dbus.Variant{}, fmt.Errorf("unexpected property %q", prop)
}

func (fc *fakeCaller) setProp(ctx context.Context, iface, prop string, value interface{}) error {
	fc.b.mu.Lock()
	defer fc.b.mu.Unlock()
	switch prop {
	case "Powered":
		if fc.b.setPoweredErr != nil {
			return fc.b.setPoweredErr
		}
		b, ok := value.(bool)
		if !ok {
			return fmt.Errorf("Powered: expected bool, got %T", value)
		}
		fc.b.powered = b
		return nil
	case "Trusted":
		b, ok := value.(bool)
		if !ok {
			return fmt.Errorf("Trusted: expected bool, got %T", value)
		}
		fc.b.trusted = b
		return nil
	case "AutoConnect":
		b, ok := value.(bool)
		if !ok {
			return fmt.Errorf("AutoConnect: expected bool, got %T", value)
		}
		fc.b.autoConnect = b
		return nil
	}
	return fmt.Errorf("unexpected property %q", prop)
}
