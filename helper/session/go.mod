module electric-eel-session

go 1.26.5

require (
	github.com/teslamotors/vehicle-command v0.4.1
	google.golang.org/protobuf v1.36.12
)

// Local patch of vehicle-command v0.4.1 with upstream PR #443
// (navigation_waypoints_request, tag 90) applied — see
// docs/vehicle-command-patch.md. The proxy/command.go
// hunk of that PR is intentionally NOT included: this app is BLE-only,
// and the proxy is the internet path.
replace github.com/teslamotors/vehicle-command => ./thirdparty/vehicle-command

require (
	github.com/cronokirby/saferith v0.33.0 // indirect
	github.com/golang-jwt/jwt/v5 v5.2.2 // indirect
	golang.org/x/sys v0.51.0 // indirect
)
