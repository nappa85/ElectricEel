package library

import "errors"

// The vehicle address is kept by Rust in config.json between runs, so that
// the pending connect (Adapter1.ConnectDevice) can start before the vehicle
// is rediscovered: BlueZ forgets an unpaired vehicle whenever a connect
// fails, and after a restart only a scan finds it again (field log, 0.4.0-3:
// an hour of discovery bursts before the vehicle was seen). Rust clears it
// when the VIN changes. Only public addresses are kept: a random one would
// not identify the vehicle on the next run.

// parseVehicleAddress validates an address passed in by Rust.
func parseVehicleAddress(raw []byte) (string, error) {
	address := string(raw)
	if !validVehicleAddress(address) {
		return "", errors.New("vehicle address: invalid")
	}
	return address, nil
}

// validVehicleAddress accepts only AA:BB:CC:DD:EE:FF with uppercase hex
// digits, the form BlueZ uses in object paths.
func validVehicleAddress(address string) bool {
	if len(address) != 17 {
		return false
	}
	for i := 0; i < len(address); i++ {
		c := address[i]
		if i%3 == 2 {
			if c != ':' {
				return false
			}
			continue
		}
		if !(c >= '0' && c <= '9' || c >= 'A' && c <= 'F') {
			return false
		}
	}
	return true
}
