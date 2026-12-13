package library

import "testing"

func TestRestoreVehicleAddress(t *testing.T) {
	scalar := make([]byte, 32)
	scalar[31] = 1
	tesla, err := NewTesla("5YJ3E1EA7KF000001", "", scalar)
	if err != nil {
		t.Fatal(err)
	}
	if err := tesla.RestoreVehicleAddress(nil); err != nil || tesla.vehicleAddress != "" {
		t.Fatalf("empty address: %v %q", err, tesla.vehicleAddress)
	}
	for _, bad := range []string{"c0:ff:ee:12:34:56", "C0-FF-EE-12-34-56", "C0:FF:EE:12:34", "C0:FF:EE:12:34:5G", "C0:FF:EE:12:34:56 public"} {
		if err := tesla.RestoreVehicleAddress([]byte(bad)); err == nil || tesla.vehicleAddress != "" {
			t.Fatalf("accepted %q", bad)
		}
	}
	if err := tesla.RestoreVehicleAddress([]byte("C0:FF:EE:12:34:56")); err != nil || tesla.vehicleAddress != "C0:FF:EE:12:34:56" {
		t.Fatalf("valid address: %v %q", err, tesla.vehicleAddress)
	}
}
