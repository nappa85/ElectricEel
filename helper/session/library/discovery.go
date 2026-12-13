package library

import (
	"context"
	"time"

	"electric-eel-session/bluez"
)

func (t *Tesla) observe(event Observation) {
	if t.emit != nil {
		t.emit(event)
	}
}

// reapWatch releases a watcher whose goroutine exited after reporting a
// failure, so WatchStart can install a working one and connect does not
// wait for targets a dead watcher can never deliver.
func (t *Tesla) reapWatch() {
	if t.watchDone == nil {
		return
	}
	select {
	case <-t.watchDone:
		t.stopWatch()
	default:
	}
}

// linkRecheck and watchRecheck bound how long the discovery goroutine sleeps
// without an event. They are safety nets: links, advertisements and adapter
// changes all wake it directly. Shorter values only cost battery.
const (
	linkRecheck  = 10 * time.Second
	watchRecheck = 10 * time.Second
)

// waitOrLink waits for an advertisement, returning early with no result when
// the link state changes.
func waitOrLink(ctx context.Context, watcher *bluez.Watcher, linkChanged <-chan struct{}) (*bluez.ScanResult, error) {
	waitCtx, cancel := context.WithCancel(ctx)
	relay := make(chan struct{})
	go func() {
		defer close(relay)
		select {
		case <-linkChanged:
			cancel()
		case <-waitCtx.Done():
		}
	}()
	result, err := watcher.Wait(waitCtx)
	cancel()
	// A wake consumed by the relay is acted on: the caller rereads the link
	// state after this returns.
	<-relay
	return result, err
}

func (t *Tesla) startWatch(ctx context.Context) error {
	t.reapWatch()
	if t.watcher != nil {
		return nil
	}
	if t.bus == nil {
		bus, err := bluez.Open(t.diagnostic)
		if err != nil {
			return err
		}
		t.bus = bus
	}
	watcher, err := t.bus.Watch(ctx, t.adapter, t.vin)
	if err != nil {
		return err
	}
	t.watcher = watcher
	if t.vehicleAddress != "" {
		// Lets passive mode start before the vehicle is seen again.
		watcher.SeedVehicle(t.vehicleAddress, bluez.AddressTypePublic)
	}
	root := t.root
	if root == nil {
		root = context.Background()
	}
	watchCtx, cancel := context.WithCancel(root)
	t.watchCancel, t.watchDone = cancel, make(chan struct{})
	done := t.watchDone
	if t.linkActive.Load() {
		watcher.Pause(ctx)
	}
	linkChanged := t.linkEvents()
	go func() {
		defer close(done)
		defer t.backgroundGuard()
		// Rust keeps the phone awake unless the vehicle can be waited for by
		// address: report it now and whenever it changes (bluetoothd
		// restarted with or without -E).
		byAddress := watcher.ConnectsByAddress()
		t.observe(Observation{Kind: 8, Value: boolValue(byAddress)})
		for watchCtx.Err() == nil {
			if now := watcher.ConnectsByAddress(); now != byAddress {
				byAddress = now
				t.observe(Observation{Kind: 8, Value: boolValue(byAddress)})
			}
			t.watchControl.Lock()
			connected := t.linkActive.Load()
			if !connected {
				// Passive once connected before, or right away when
				// bluetoothd can connect by address (bluetoothd -E).
				watcher.SetPassive(t.autoArmed.Load() || watcher.CanConnectByAddress())
				watcher.Resume()
			}
			t.watchControl.Unlock()
			if connected {
				// Discovery is paused while linked; sleep until the link
				// state changes. The timeout only bounds a missed wake.
				select {
				case <-watchCtx.Done():
					return
				case <-linkChanged:
				case <-time.After(linkRecheck):
				}
				continue
			}
			// Wait returns on a fresh advertisement or a discovery state
			// change. A link that starts meanwhile pauses the watcher, so a
			// late wake here costs nothing; the timeout only rechecks it.
			pollCtx, pollCancel := context.WithTimeout(watchCtx, watchRecheck)
			result, err := waitOrLink(pollCtx, watcher, linkChanged)
			pollCancel()
			if watchCtx.Err() != nil {
				return
			}
			if err != nil {
				failure := classify(err)
				t.observe(Observation{Kind: 5, Status: failure.Status, Error: failure.Error})
				return // Rust owns retry and watcher replacement.
			}
			if result != nil && result.HasRSSI && !t.linkActive.Load() {
				t.targetMu.Lock()
				t.target++
				t.lastTarget, t.targetAt = result, time.Now()
				token := t.target
				if t.targets == nil {
					t.targets = make(map[uint64]discoveryTarget)
				}
				for token, record := range t.targets {
					if time.Since(record.at) > 5*time.Second || token+64 < t.target {
						delete(t.targets, token)
					}
				}
				t.targets[token] = discoveryTarget{result: result, at: t.targetAt}
				t.targetMu.Unlock()
				t.observe(Observation{Kind: 1, Target: token, RSSI: int32(result.RSSI)})
			}
		}
	}()
	return nil
}

func (t *Tesla) stopWatch() {
	if t.watchCancel == nil {
		return
	}
	t.watchCancel()
	<-t.watchDone
	if t.watcher != nil {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		t.watcher.Stop(ctx)
		cancel()
	}
	t.watchCancel, t.watchDone, t.watcher = nil, nil, nil
	t.targetMu.Lock()
	t.lastTarget = nil
	t.target++
	clear(t.targets)
	t.targetMu.Unlock()
}

func boolValue(b bool) uint32 {
	if b {
		return 1
	}
	return 0
}
