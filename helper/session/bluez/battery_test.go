package bluez

import (
	"context"
	"fmt"
	"testing"
	"time"

	"github.com/godbus/dbus"
)

func hasRule(bus *fakeBluez, rule []dbus.MatchOption) bool {
	return bus.rules[fmt.Sprint(rule)] > 0
}

func waitBriefly(t *testing.T, w *Watcher) *ScanResult {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 300*time.Millisecond)
	defer cancel()
	result, err := w.Wait(ctx)
	if err != nil {
		t.Fatalf("Wait: %v", err)
	}
	return result
}

func TestWatcherSubscribesOnlyToTheVehicleOnceKnown(t *testing.T) {
	bus := newFakeBluez()
	vin := "5YJ3E1EA0PF000000"
	bus.dev = &fakeDevice{path: bus.devPath(), name: vehicleBeaconName(vin), rssi: -55}
	adapter := dbus.ObjectPath("/org/bluez/hci0")
	w, err := newWatcher(context.Background(), bus, "", vin)
	if err != nil {
		t.Fatal(err)
	}
	// The vehicle is not cached yet: every device's updates are needed to
	// find its name.
	if !hasRule(bus, deviceRule(adapter, "")) {
		t.Fatalf("unknown vehicle must watch every device: %v", bus.rules)
	}
	waitBriefly(t, w)
	if !hasRule(bus, deviceRule(adapter, "")) {
		t.Fatal("subscription narrowed before the vehicle was identified")
	}

	bus.emitSignal(&dbus.Signal{
		Name: objMgrIface + ".InterfacesAdded", Path: "/",
		Body: []interface{}{bus.devPath(), map[string]map[string]dbus.Variant{deviceIface: {
			"Name": dbus.MakeVariant(vehicleBeaconName(vin)), "RSSI": dbus.MakeVariant(int16(-60)),
		}}},
	})
	if result := waitBriefly(t, w); result == nil || result.RSSI != -60 {
		t.Fatalf("vehicle advertisement not delivered: %+v", result)
	}
	waitBriefly(t, w)
	if hasRule(bus, deviceRule(adapter, "")) || !hasRule(bus, deviceRule(adapter, bus.devPath())) {
		t.Fatalf("subscription did not narrow to the vehicle: %v", bus.rules)
	}
	if !hasRule(bus, propertiesRule(dbus.WithMatchObjectPath(adapter))) {
		t.Fatal("adapter state must stay subscribed")
	}

	// The vehicle reappears under another address: InterfacesAdded is still
	// delivered and the rule follows it.
	moved := dbus.ObjectPath("/org/bluez/hci0/dev_112233445566")
	bus.emitSignal(&dbus.Signal{
		Name: objMgrIface + ".InterfacesAdded", Path: "/",
		Body: []interface{}{moved, map[string]map[string]dbus.Variant{deviceIface: {
			"Name": dbus.MakeVariant(vehicleBeaconName(vin)), "RSSI": dbus.MakeVariant(int16(-61)),
		}}},
	})
	if result := waitBriefly(t, w); result == nil || result.Path != moved {
		t.Fatalf("moved vehicle not delivered: %+v", result)
	}
	waitBriefly(t, w)
	if hasRule(bus, deviceRule(adapter, bus.devPath())) || !hasRule(bus, deviceRule(adapter, moved)) {
		t.Fatalf("subscription did not follow the vehicle: %v", bus.rules)
	}

	w.Stop(context.Background())
	if len(bus.rules) != 0 {
		t.Fatalf("Stop left match rules behind: %v", bus.rules)
	}
}

func TestWatcherSeededFromCacheSubscribesToTheVehicleAtOnce(t *testing.T) {
	bus, w := eventWatcher(t)
	waitBriefly(t, w)
	if !hasRule(bus, deviceRule("/org/bluez/hci0", bus.devPath())) || len(bus.rules) != 3 {
		t.Fatalf("cached vehicle should be the only device watched: %v", bus.rules)
	}
}

func TestWatcherDoesNotRecheckDiscoveryOnEveryAdvertisement(t *testing.T) {
	bus, w := eventWatcher(t)
	waitBriefly(t, w)
	reads := bus.discoveringReads
	for i := 0; i < 5; i++ {
		emitDeviceProperties(bus, map[string]dbus.Variant{"RSSI": dbus.MakeVariant(int16(-50 - i))})
		if result := waitBriefly(t, w); result == nil {
			t.Fatalf("advertisement %d not delivered", i)
		}
	}
	if bus.discoveringReads != reads {
		t.Fatalf("each advertisement re-read Discovering: %d reads", bus.discoveringReads-reads)
	}

	// An adapter change, such as discovery stopping, triggers a check.
	bus.discovering = false
	bus.emitSignal(&dbus.Signal{
		Name: propsIface + ".PropertiesChanged", Path: "/org/bluez/hci0",
		Body: []interface{}{adapterIface, map[string]dbus.Variant{"Discovering": dbus.MakeVariant(false)}, []string{}},
	})
	waitBriefly(t, w)
	if !bus.discovering {
		t.Fatal("discovery was not restarted after the adapter reported it stopped")
	}
}

func TestWatcherRestartsDiscoveryAfterPause(t *testing.T) {
	bus, w := eventWatcher(t)
	waitBriefly(t, w)
	w.Pause(context.Background())
	if bus.discovering {
		t.Fatal("Pause left discovery running")
	}
	w.Resume()
	waitBriefly(t, w)
	if !bus.discovering {
		t.Fatal("Resume did not restart discovery")
	}
}
