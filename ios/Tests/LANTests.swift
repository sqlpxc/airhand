import CoreGraphics
import Foundation
import XCTest
@testable import Airhand

final class LANTests: XCTestCase {
    private let lan = LANEndpoint.server
    private let hostKey = String(repeating: "ab", count: 32)
    private let resume = String(repeating: "cd", count: 16)

    func testLANAddressesCanonicalizeBeforeAnyDeviceLookup() {
        let valid = [
            " 192.168.1.2:4434\n": "192.168.1.2:4434",
            "10.0.0.2:00001": "10.0.0.2:1",
            "172.16.0.1:65535": "172.16.0.1:65535",
            "172.31.255.254": "172.31.255.254:4434",
            "100.64.0.0": "100.64.0.0:4434",
            "100.127.255.255:5555": "100.127.255.255:5555",
            "airhand://lan/100.101.102.103:4434": "100.101.102.103:4434",
            "[FC00:0000:0000:0:0:0:0:1]:80": "[fc00::1]:80",
            "[FDFF:1234::1]": "[fdff:1234::1]:4434",
            "fd00::1": "[fd00::1]:4434",
            "fd00::1:1234": "[fd00::1:1234]:4434",
            "airhand://lan/[fd00::1]:4434": "[fd00::1]:4434",
        ]
        for (input, address) in valid {
            XCTAssertEqual(LANEndpoint.pasted(input)?.address, address, input)
            XCTAssertEqual(LANEndpoint(address)?.address, address)
        }
        XCTAssertNil(Relay.canonicalAddress(lan))
        XCTAssertEqual(Relay.canonicalAddress("lan:4434"), "lan:4434")
    }

    func testInvalidDestinationsNeverFallThroughToDNSOrControlCodes() {
        let bad = [
            "", "123456", "localhost:4434", "phone.local:4434", "192.168.1.2.:4434", "10.1:2", "10.0.01.2:3",
            "10.0.0.256:2", "10.0.0.1:0", "10.0.0.1:", "10.0.0.1:+1", "10.0.0.1:-1", "10.0.0.1:６",
            "10.0.0.1:65536", "10.0.0.1:8:9", "10.0.0.1:80\0", "10.0.0.1#x", "10.0.0.1?pairing=654321",
            "0.0.0.0:1", "127.0.0.1:2", "8.8.8.8:4434", "169.254.1.1:4434",
            "100.63.255.255", "100.128.0.0", "100.64.0.1:0", "[::ffff:100.64.0.1]:4434",
            "172.15.255.255:1", "172.32.0.0:1", "192.169.1.1:2", "224.0.0.1:9", "255.255.255.255:9",
            "[::]:4434", "[::1]:4434", "[::ffff:192.168.0.1]:1", "[2001:db8::1]:1", "[fe80::1]:1",
            "[fc::1]:4434", "[fd1::1]:4434", "[0fc0::1]:4434", "fd1::1", "[fd00::1%en0]:1",
            "[fd00::1%0]:1", "[fd00::1\0]:1", "[fd00::1]:0", "[fd00::1]:65536", "[fd00::1]:+123",
            "https://10.0.0.1:80", "user@10.0.0.1:5", "[10.0.0.1]:80", "airhand://connect/123456",
        ]
        for text in bad { XCTAssertNil(LANEndpoint.pasted(text), text) }
    }

    @MainActor
    func testQRAndSystemLinksContainExactlyTheAddress() throws {
        for address in ["192.168.1.2:4434", "100.101.102.103:4434", "[fd00::1]:4434"] {
            let endpoint = try XCTUnwrap(LANEndpoint(address))
            let payload = "airhand://lan/" + address
            XCTAssertEqual(endpoint.qrPayload, payload)
            XCTAssertEqual(LANEndpoint.scanned(payload), endpoint)
            XCTAssertEqual(LANEndpoint.opened(try XCTUnwrap(URL(string: payload))), endpoint)
            let qr = try XCTUnwrap(LANQRCode.makeImage(endpoint))
            XCTAssertEqual(qr.width, qr.height)
            XCTAssertGreaterThan(qr.width, 20)
            for extra in ["?pairing=123456", "?key=x", "#fragment", "/", "\n", " ", "\0"] {
                XCTAssertNil(LANEndpoint.scanned(payload + extra))
            }
            XCTAssertNil(LANEndpoint.scanned(address))
        }
        let escaped = try XCTUnwrap(URL(string: "airhand://lan/%5Bfd00::1%5D:4434"))
        XCTAssertEqual(LANEndpoint.opened(escaped)?.address, "[fd00::1]:4434")
        for payload in ["airhand://lan/10.0.0.1", "airhand://lan/[FD00::1]:4434", "airhand://lan/10.0.0.1:04434",
                        "airhand://lan/8.8.8.8:4434", "airhand://lan/10.0.0.1:44?pairing=123456",
                        "airhand://lan/%5Bfd00::1%5D:4434", "airhand://lan/user@192.168.1.2:4434",
                        "airhand://lan/192.168.1.2%3A4434", "airhand://connect/123456", "airhand://lan/123456"] {
            XCTAssertNil(LANEndpoint.scanned(payload), payload)
        }
    }

    func testLANSelectionIsIndependentOfRelayTrustAndListener() throws {
        var settings = AppSettings(seed: "")
        XCTAssertTrue(settings.relays.isEmpty)
        XCTAssertEqual(settings.controllerServer, lan)
        XCTAssertFalse(settings.lanEnabled)
        XCTAssertTrue(settings.sharedServers.isEmpty)
        XCTAssertEqual(settings.lanPort, 4434)
        settings.setRelay(original: nil, address: "lan:4434", fingerprint: hostKey)
        XCTAssertEqual(settings.controllerServer, "lan:4434")
        settings.useLAN = true
        let saved = try JSONDecoder().decode(AppSettings.self, from: JSONEncoder().encode(settings))
        XCTAssertEqual(saved.controllerServer, lan)
        XCTAssertEqual(saved.selectedServer, "lan:4434")
        XCTAssertNil(saved.relay(lan))
        XCTAssertFalse(saved.lanEnabled)
        let config = try XCTUnwrap(saved.controllerConfig(address: lan, identity: hostKey, name: "Test", os: "iOS"))
        XCTAssertEqual(config.str("server"), "lan")
        XCTAssertEqual(config.str("fingerprint"), "")
        XCTAssertTrue(config["trust"] is NSNull)
        XCTAssertEqual(config.str("identity"), hostKey)
        XCTAssertNil(config["lanPort"])
        settings.useLAN = false
        XCTAssertEqual(settings.controllerServer, "lan:4434")
        XCTAssertEqual(settings.selectedRelay.verified, hostKey)
    }

    func testLANDevicesAndPinsAreIsolatedAndNeverWatched() throws {
        let file = "devices-\(UUID().uuidString).json"
        defer { SharedStore.remove(file) }
        let store = DeviceStore(file: file)
        let address = "192.168.1.2:4434"
        let server = "lan:4434"
        let relayKey = String(repeating: "12", count: 32)
        store.connected(server: server, code: "123456", name: "Relay", os: "macOS", resume: resume, hostKey: relayKey)
        store.connected(server: lan, code: address, name: "LAN", os: "iPadOS", resume: resume, hostKey: hostKey)
        store.connected(server: lan, code: "123456", name: "Invalid", os: "", resume: resume, hostKey: relayKey)
        store.connected(server: lan, code: "8.8.8.8:1", name: "Public", os: "", resume: resume, hostKey: relayKey)
        let saved = DeviceStore(file: file)
        XCTAssertEqual(saved.list.count, 2)
        let device = try XCTUnwrap(saved.get(deviceKey(lan, address)))
        XCTAssertEqual(device.hostKey, hostKey)
        XCTAssertEqual(device.resume, "")
        XCTAssertEqual(device.defaultMode, .viewOnly)
        XCTAssertEqual(saved.devices(on: lan), [device])
        XCTAssertEqual(saved.get(deviceKey(server, "123456"))?.hostKey, relayKey)
        XCTAssertEqual(saved.get(deviceKey(server, "123456"))?.resume, resume)
        var watch = DeviceWatch(server: lan)
        XCTAssertNil(watch.setConnected(true))
        XCTAssertNil(watch.replace(saved.list + [SavedDevice(code: "123456", name: "", resume: resume, server: lan)]))
        XCTAssertNil(watch.setConnected(false))
        saved.remove(device.id)
        XCTAssertEqual(saved.list.count, 1)
        XCTAssertEqual(saved.list.first?.hostKey, relayKey)
    }

    func testLANHandshakeRetainsPinAndModeNotRelayCredentials() throws {
        let address = "[fd00::1]:4434"
        for mode in [SessionMode.viewOnly, .desktop, .terminal] {
            let command = Commands.connect(code: address, resume: resume, settings: Preset.hd.quality(.h265),
                                           mode: mode, hostKey: hostKey, pairing: "012345", audio: false, route: .relayOnly)
            XCTAssertEqual(command.str("code"), address)
            XCTAssertTrue(command["resume"] is NSNull)
            XCTAssertNil(command["route"])
            XCTAssertEqual(command.str("hostKey"), hostKey)
            XCTAssertEqual(command.obj("mode")?.str("kind"), mode.kind)
            XCTAssertEqual(command.str("pairing"), "012345")
        }
        let target = SavedDevice(code: address, name: "", resume: resume, hostKey: hostKey, server: lan)
        let action = try XCTUnwrap(Commands.deviceAction(.lockScreen, device: target))
        XCTAssertEqual(action.str("code"), address)
        XCTAssertEqual(action.str("hostKey"), hostKey)
        XCTAssertEqual(action.str("action"), "lockScreen")
        XCTAssertTrue(action["resume"] is NSNull)
        XCTAssertNil(Commands.deviceAction(.lockScreen, device: SavedDevice(code: address, name: "", server: lan)))
    }

    func testLANReconnectUsesAuthenticatedGrantAndNeverReplaysPairing() {
        let address = "10.0.1.2:4434"
        var attempts: [JSON] = []
        var pin: String?
        let connection = SessionConnection(code: address) { _, command in
            guard command.str("cmd") == "connect" else { return [:] }
            attempts.append(command)
            if attempts.count == 1 {
                return ["ok": ["sid": 1, "code": address, "resume": NSNull(), "hostKey": self.hostKey] as JSON]
            }
            return ["err": ["kind": "hostKeyChanged", "recovery": ["action": "stop"]] as JSON]
        }
        connection.relay(1, .connected)
        connection.run(pairing: "123456", phase: { _ in }, command: { pairing, failures, automatic in
            Commands.connect(code: address, resume: nil, settings: Preset.hd.quality(.h264), mode: .viewOnly,
                             hostKey: pin, pairing: pairing, audio: true, automatic: automatic, failures: failures)
        }) { _, ok, _ in
            pin = ok.str("hostKey")
            return .closed(["reason": ["kind": "hostUnresponsive"], "recovery": ["action": "after", "delayMs": 1, "failures": 0]])
        }
        XCTAssertEqual(attempts.count, 2)
        XCTAssertEqual(attempts.first?.str("pairing"), "123456")
        XCTAssertTrue(attempts.last?["pairing"] is NSNull)
        XCTAssertTrue(attempts.last?["resume"] is NSNull)
        XCTAssertEqual(attempts.last?.str("hostKey"), hostKey)
        XCTAssertEqual(attempts.last?.str("code"), address)
        XCTAssertEqual(attempts.last?.bool("automatic"), true)
    }

    func testControllerBridgeStartsOfflineWithoutRelayOrWatch() throws {
        let app = AppSettings(seed: "")
        let config = try XCTUnwrap(app.controllerConfig(address: app.controllerServer, identity: hostKey, name: "Test", os: "iOS"))
        let handle = try Native.ctlStart(Json.string(config))
        defer { Native.ctlStop(handle) }
        let text = try XCTUnwrap(Native.ctlPollEvent(handle, 100))
        let event = try XCTUnwrap(Json.parse(text))
        XCTAssertEqual(event.str("type"), "server")
        XCTAssertEqual(ServerState.parse(event.obj("state")), .connected)
        for address in ["192.168.1.2:4434", "100.101.102.103:4434", "[fd00::1]:4434"] {
            // 没有固定公钥也没有配对码时，核心应直接要求配对，不会向未验证的目标发出探测。
            let request = Commands.connect(code: address, resume: nil, settings: Preset.hd.quality(.h264), mode: .viewOnly,
                                           hostKey: nil, pairing: nil, audio: false)
            let error = try XCTUnwrap(Json.parse(Native.ctlCall(handle, Json.string(request)))?.obj("err"))
            XCTAssertEqual(Problem.parse(error).kind, "pairingRequired")
            XCTAssertEqual(Commands.recovery(error), .stop)
        }
        let cmd = Commands.connect(code: "123456", resume: nil, settings: Preset.hd.quality(.h264), mode: .viewOnly,
                                   hostKey: nil, pairing: nil, audio: false)
        let failure = try XCTUnwrap(Json.parse(Native.ctlCall(handle, Json.string(cmd)))?.obj("err"))
        XCTAssertEqual(failure.str("kind"), "failed")
        XCTAssertEqual(Commands.recovery(failure), .stop)
        XCTAssertNil(Native.ctlPollEvent(handle, 0))
    }

    func testLostGrantBeforeHelloOffersCancelAndInterruptsBackoff() {
        let address = "192.168.1.2:4434"
        let retry = DispatchSemaphore(value: 0)
        let done = DispatchSemaphore(value: 0)
        let connection = SessionConnection(code: address) { _, command in
            if command.str("cmd") == "disconnect" { return [:] }
            return ["ok": ["sid": 3]]
        }
        connection.relay(1, .connected)
        DispatchQueue.global().async {
            connection.run(pairing: "123456", phase: { phase in
                guard case .reconnecting = phase else { return XCTFail("expected a reconnect") }
                XCTAssertTrue(phase.isDialing)
                retry.signal()
            }, command: { _, _, _ in ["cmd": "connect"] }) { _, _, _ in
                .closed(["reason": ["kind": "hostUnresponsive"], "recovery": ["action": "after", "delayMs": 30000, "failures": 1]])
            }
            done.signal()
        }
        XCTAssertEqual(retry.wait(timeout: .now() + 2), .success)
        connection.cancel()
        XCTAssertEqual(done.wait(timeout: .now() + 2), .success)
        XCTAssertFalse(RemoteSession.Phase.live.isDialing)
        XCTAssertFalse(RemoteSession.Phase.closed.isDialing)
    }
}
