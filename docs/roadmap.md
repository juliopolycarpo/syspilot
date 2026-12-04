# Roadmap

What SysPilot does today, and what comes next.

## Done

- [x] Enforcement engine with exact revert and contested handling
- [x] Service, installer and command line
- [x] Sourced tweak catalog
- [x] Sensor providers (operating system, GPU, storage; CPU, board and chipset through PawnIO)
- [x] Desktop app with Simple and Advanced levels
- [x] Sensor logging to CSV from the app
- [x] First release (0.1.0 as a pre-release, 0.1.1 as the first full release)
- [x] A Windows Installer package that removes everything it installed
- [x] Updates: told about by default, automatic or off by choice, accepted only with the release key's signature
- [x] Fan control core: curve engine, board catalog and fail-safes, compiled out of releases and tested against recordings only ([what must be validated first](research/fan-control.md))
- [x] Fan curves in the service and the app (a Fans page, curves read from the profile), behind the same feature and replay-tested only
- [x] Tuning through the vendor's driver: power limit, clocks and voltages of Radeon RX 400 and RX 500 cards, with a Tuning page
- [x] A Power page: power plans per power source, sleep, buttons and lid, battery, hibernation and fast startup, kept on request
- [x] A Microsoft Edge page: sync, tracking prevention, Copilot and the sidebar, search, privacy, system and performance, through Edge's policies
- [x] A Time and language page: time zone, clock sync, languages, keyboards and formats, kept on request, and spelling
- [x] The app, the update window and the catalog in English, Portuguese (Brazil), Spanish and French

## Next

- [ ] Authenticode signing, so that Windows names the publisher (waits for a certificate)
- [ ] Sensors verified on more machines (AMD processors, memory modules, more Super I/O chips); what was found so far is in [the reference machine](research/reference-machine.md)
- [ ] Fan control validated on a real board, then enabled for that board only
- [ ] A curve editor in the app
- [ ] Tuning for newer Radeon cards, NVIDIA cards and processors that allow it
- [ ] The service's own messages in every language the app speaks
