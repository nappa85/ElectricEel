Name:       harbour-electric-eel
Summary:    Control your Tesla over Bluetooth, and from afar
Version:    1.0.0
Release:    1
License:    ASL 2.0
URL:        https://github.com/nappa85/ElectricEel
Source0:    %{name}-%{version}.tar.bz2
Requires:   sailfishsilica-qt5
Requires:   libkeepalive
# The QML modules imported besides Silica (packages as the 5.2 target names
# them): Nemo.DBus, Nemo.Notifications. Sailfish.Pickers
# (sailfish-components-pickers-qt5) and Sailfish.Share
# (sailfishshare-components) are used too, but Harbour validation refuses
# them as dependencies ("Dependency not allowed"): the store takes them as
# part of the system.
Requires:   nemo-qml-plugin-dbus-qt5
Requires:   nemo-qml-plugin-notifications-qt5
# The Fleet API login page (FleetLoginPage.qml).
Requires:   sailfish-components-webview-qt5
Requires:   sailfish-components-webview-qt5-popups
Requires:   sailfish-components-webview-qt5-pickers
# The private key is stored in Sailfish Secrets (encrypted storage plugin).
Requires:   sailfishsecretsdaemon-secretsplugins-default
BuildRequires:  pkgconfig(sailfishapp) >= 1.0.2
BuildRequires:  pkgconfig(Qt5Core)
BuildRequires:  pkgconfig(Qt5Qml)
BuildRequires:  pkgconfig(Qt5Quick)
BuildRequires:  pkgconfig(Qt5DBus)
BuildRequires:  pkgconfig(sailfishsecretscrypto)
BuildRequires:  desktop-file-utils

# Private library must not advertise a system-wide RPM capability.
%define __provides_exclude_from ^%{_datadir}/%{name}/lib/.*$
%define __requires_exclude ^libteslable\.so.*$

%description
Sandboxed Silica UI for controlling a Tesla over Bluetooth, grouped like
the official Tesla app: quick actions, climate, charging, locks & security,
trunk/frunk/windows, media, software, keys and diagnostics. BLE transport
runs through a cooperative org.bluez backend (no raw HCI takeover), driven
by an in-process Rust control core (staticlib) using a private Go protocol
library through an asynchronous C ABI. No privileged helper service,
no CAP_NET_ADMIN, no devel-su - a single self-contained Harbour app.
Out of Bluetooth range, commands and the car's status can go through
Home Assistant's Tesla Fleet integration or Tesla's Fleet API, with your
own developer app.

%prep
%setup -q -n %{name}-%{version}

%build
%qmake5
make %{?_smp_mflags}

%install
rm -rf %{buildroot}
%qmake5_install

chmod 0644 %{buildroot}%{_datadir}/%{name}/lib/libteslable.so
strip --strip-unneeded %{buildroot}%{_bindir}/%{name}
strip --strip-unneeded %{buildroot}%{_datadir}/%{name}/lib/libteslable.so

desktop-file-install --delete-original \
  --dir %{buildroot}%{_datadir}/applications \
   %{buildroot}%{_datadir}/applications/*.desktop

%files
%defattr(-,root,root,-)
%{_bindir}/%{name}
%{_datadir}/%{name}
%{_datadir}/applications/%{name}.desktop
%{_datadir}/icons/hicolor/*/apps/%{name}.png

%changelog
* Thu Dec 31 2026 Marco Napetti <marco.napetti@proton.me> - 1.0.0-1
- Away from the car, a command Bluetooth could not send goes through Tesla even when the phone key's link is up, and one Tesla hands back to Bluetooth waits its turn there. Wake through Tesla no longer pays to wake a car that is already online, and says so when the car is offline
- The phone key keeps its link when you open the app after the phone slept, starts after a reboot as soon as you unlock the phone, and the app shows when a command connected or lost the link
- The secure storage's unlock prompt no longer comes back right after you dismiss it, nor during another one
- Through Home Assistant, the rear trunk is moved only from a position Home Assistant knows, also right after Wake Vehicle; Volume Up and Down are no longer sent there, as Home Assistant could do nothing or set another volume
- Map links read more as their sites write them: Yandex Maps (a route's end, a selected place, What's here), Google and Apple directions without a destination, and coordinates written on a later line of shared text; plain numbers there, like a meeting's time, stay text
- The main page shows "Waiting for the car" when the link drops during a reading, reads the status when the phone key connects with the app open, and no longer reads Home Assistant or Tesla again and again after a failure
- Erase Guest Data and Replace Key count down before they run, and nothing else starts meanwhile; the cover's Retry is a cover action you can tap
* Sun Dec 27 2026 Marco Napetti <marco.napetti@proton.me> - 0.8.0-1
- Control the car out of Bluetooth range through Tesla's servers, chosen in Settings: with Home Assistant's Tesla Fleet integration, or by logging in to Tesla with your own Tesla developer app. Commands and the main page's status work away from the car. Through Tesla, a sleeping car is woken only when you choose Wake Vehicle; Home Assistant wakes it for any command. In range, the phone key always uses Bluetooth
- With Home Assistant, the main page's status comes from the Tesla Fleet Telemetry integration too when Home Assistant has it: lock, doors, trunks, each window, battery and charging as the car last sent them, also after Home Assistant restarts. Settings shows how many of its readings were found, and connecting again keeps the saved token when the field is left empty
- Add another app's key to the car from its tesla.com/_ak link, which now opens in ElectricEel: the key is added as Tesla's app adds it, as a fleet manager key
- Open map links in ElectricEel to send the place to the car's navigation
- Name the car's keys on the phone, when adding them or later with Rename, to tell them apart
- Command results are now readable instead of raw data, and the car's keys and charging schedules have their own pages
- After an update, ElectricEel shows what changed the first time you open it; Settings shows every version's changes under What's new, next to the version, which is now a single one for the whole app
* Sat Dec 26 2026 Marco Napetti <marco.napetti@proton.me> - 0.7.1-1
- Fix the car's first request for the key failing on each connection, which showed a brief phone key error and could delay a handle-pull unlock by a second
- Record the battery level in the phone-key log at each wake-up, to measure the phone key's battery use
* Fri Dec 25 2026 Marco Napetti <marco.napetti@proton.me> - 0.7.0-1
- Notify when a new version is available: checked on GitHub once a day, without waking the phone. The notification can open the release page, skip that version or stop the checks; turn them off in Settings under Check for updates. ElectricEel now has the Internet permission, used only for this
- Refresh the car's status on the main page as soon as the phone key connects, without a manual update
- When ElectricEel stops after an internal error, a notification says the phone key is off, instead of it stopping silently; the next start says so too, and the error is kept in the logs
* Fri Dec 18 2026 Marco Napetti <marco.napetti@proton.me> - 0.6.0-1
- Fix the phone key staying off after a reboot when ElectricEel was started before the phone was unlocked: it now asks for key storage access after the unlock and starts by itself
- Bluetooth handling rewritten in Rust: connections to the car are opened, checked and closed by the same code that runs the phone key
- Fix reconnecting to the car after its link dropped: the phone key no longer retries on the lost link and gets in the way of the next one, which could push it back to scanning
- Fix the phone key reconnecting up to a second late, or not until the phone woke up, after a status check found it disconnected
- Reconnect to the car as soon as Bluetooth is switched back on, instead of up to 30 seconds later; with Bluetooth off for several minutes, the phone no longer falls back to scanning for the car
* Thu Dec 17 2026 Marco Napetti <marco.napetti@proton.me> - 0.5.5-1
- Fix the car not unlocking on arrival after its signal had come and gone for a while: dropped connections no longer delay the next one by up to a minute
- Stop trying to connect when the car's signal is already gone
* Wed Dec 16 2026 Marco Napetti <marco.napetti@proton.me> - 0.5.4-1
- Fix battery drain: the phone could be kept awake for as long as the app ran, even with Let the phone sleep on
- Retry when the search for the car fails while the phone key is starting, instead of leaving the phone key off
* Mon Dec 14 2026 Marco Napetti <marco.napetti@proton.me> - 0.5.3-1
- Unlock on arrival without taking the phone out of the pocket: keep the phone awake for up to a minute while the car is near and the key is not yet connected, so a pending retry runs
* Mon Dec 14 2026 Marco Napetti <marco.napetti@proton.me> - 0.5.2-1
- Fix a busy loop when the car's Bluetooth link came up while the phone key was waiting to retry, at the edge of range
* Sun Dec 13 2026 Marco Napetti <marco.napetti@proton.me> - 0.5.1-1
- Don't restart the phone key right after pairing when the car's connection had just dropped
- Fix a memory-safety issue in the Bluetooth session code
- Ignore malformed file names when cleaning up old phone-key logs
* Sun Dec 13 2026 Marco Napetti <marco.napetti@proton.me> - 0.5.0-1
- Let the phone sleep while the car is away, with Bluetooth experimental mode: the car's connection wakes the phone when you walk up
- Replace Keep phone awake with a single switch; without experimental mode the phone stays awake to find the car
- Wait for the car by its Bluetooth address, remembered across restarts
- Unlock faster on arrival and retry a dropped connection at once
- Copy button for the experimental mode command in Settings
- Remove the redundant Refresh item from the main menu
- Hide Bluetooth addresses and shorten VINs in logs
* Fri Dec 11 2026 Marco Napetti <marco.napetti@proton.me> - 0.4.0-1
- Store the private key in Sailfish Secrets encrypted storage
- Reduce battery use: listen only to the car's Bluetooth signals and stop polling
- New Keep phone awake setting: Always, Battery saver or Never
- Log phone suspends to the phone-key log
- Update dependencies, including security fixes
* Fri Oct 16 2026 Marco Napetti <marco.napetti@proton.me> - 0.3.9-1
- Cover actions now require a second tap to confirm
- Keep the status notification after running a quick action
* Fri Oct 16 2026 Marco Napetti <marco.napetti@proton.me> - 0.3.8-1
- Read the car's name over Bluetooth, show it instead of the VIN and allow renaming it from Settings
- Optional silent status notification with configurable quick actions
- Cover defaults: front trunk left, rear trunk right
- Open the dashboard scrolled to the top
- Log command failures to the phone-key log
* Fri Oct 16 2026 Marco Napetti <marco.napetti@proton.me> - 0.3.7-1
- Fix phone-key proximity detection missing typical car approaches
- Log presence events and near RSSI to the phone-key log
* Thu Oct 15 2026 Marco Napetti <marco.napetti@proton.me> - 0.3.6-1
- Code cleanup
* Thu Oct 15 2026 Marco Napetti <marco.napetti@proton.me> - 0.3.5-1
- Fix dashboard freshness, pairing key validation and command parsing regressions
- Improve session concurrency and RX backpressure handling
- Complete translations in all 39 languages
* Wed Oct 14 2026 Marco Napetti <marco.napetti@proton.me> - 0.3.4-1
- Fix charging indicators, navigation share races and pairing request handling
- Report configuration load failures and validate command arguments
- Clear failed FFI outputs and cap untouched Automagic exports
* Tue Oct 13 2026 Marco Napetti <marco.napetti@proton.me> - 0.3.3-1
- Export Automagic presets through Rust using the Documents permission
- Move delayed-away policy and typed runtime notifications into Rust
- Validate Harbour packaging in CI and before release publication
* Tue Oct 13 2026 Marco Napetti <marco.napetti@proton.me> - 0.3.2-1
- Fix phone-key recovery after protocol session teardown
- Settings button writes Automagic triggers and hotspot flows for PhoneKeyEvent
  (Pauli Kettunen)
- Hotspot off waits 3 minutes unless presence_inside arrives first
  (Pauli Kettunen)
* Tue Oct 13 2026 Marco Napetti <marco.napetti@proton.me> - 0.3.1-1
- Use Go Tesla Command via FFI
* Sun Sep 27 2026 Marco Napetti <marco.napetti@proton.me> - 0.3.0-1
- CPU keepalive and move responsabilities to Rust core
* Sun Sep 27 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.12-1
- Backgroud process and logging improvements
* Sun Sep 20 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.11-1
- Share target registration: X-Share-Methods belongs in [Desktop Entry]
- Generic map-URL parsing (no per-service list)
- Parent/child transport over Unix socket with versioned handshake
* Sun Sep 20 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.10-1
- Share destination to car navigation over BLE (field-53 coordinates, field-21 address)
* Wed Aug 26 2026 Pauli Kettunen <pauligrinder@gmail.com> - 0.2.9-1
- Stabilize phone-key GATT reconnect and VCSEC presence
- Daily phone-key logs under Documents/ElectricEel
- Cover connection status and lock/trunk/frunk actions
* Sat Aug 22 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.8-1
- Restart session on wakeup
* Sat Aug 22 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.7-1
- Enable BlueZ AutoConnect
* Sat Aug 22 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.6-1
- Ensure child process is killed with parent
* Tue Aug 18 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.5-1
- Phone as key
* Tue Aug 18 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.4-1
- Fix sliders
* Sat Aug 15 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.3-1
- Busy indicator in config pages
* Fri Aug 14 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.2-1
- Keyless drive
* Thu Aug 13 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.1-1
- Proximity unlock
* Thu Aug 13 2026 Marco Napetti <marco.napetti@proton.me> - 0.2.0-1
- Renamed the app from harbour-teslacontrol to harbour-electric-eel (ElectricEel)
- BlueZ D-Bus BLE backend; in-process Rust core, no privileged helper service
* Wed Aug 12 2026 Marco Napetti <marco.napetti@proton.me> - 0.1.7-1
- Avoid config edit before config load
* Wed Aug 12 2026 Marco Napetti <marco.napetti@proton.me> - 0.1.6-1
- Car model
* Wed Aug 12 2026 Marco Napetti <marco.napetti@proton.me> - 0.1.5-1
- UI improvements
* Tue Aug 11 2026 Marco Napetti <marco.napetti@proton.me> - 0.1.4-1
- Version bump
* Tue Aug 11 2026 Marco Napetti <marco.napetti@proton.me> - 0.1.3-1
- UI revamped, thanks to @cypherpunks
* Tue Aug 11 2026 Marco Napetti <marco.napetti@proton.me> - 0.1.2-1
- Bump version
* Tue Aug 11 2026 Marco Napetti <marco.napetti@proton.me> - 0.1.1-1
- Rewrite helper in Rust
* Fri Aug 07 2026 Marco Napetti <marco.napetti@firma.ai> - 0.1.0-1
- Initial packaging.
