import SwiftUI

struct StreamResolutionPicker: View {
    @Binding var selection: StreamResolution

    var body: some View {
        Picker(L.t("stream_resolution"), selection: $selection) {
            ForEach(StreamResolution.allCases, id: \.self) { option in
                switch option {
                case .auto: Text(L.t("stream_auto")).tag(option)
                case .native: Text(L.t("stream_native")).tag(option)
                default: Text(verbatim: "\(option.cap(0))p").tag(option)
                }
            }
        }
    }
}

/// 设置：服务器、本机、远程控制的默认值、数据、关于
struct SettingsView: View {
    @Bindable var app: AppModel
    private struct ServerTarget: Identifiable {
        let original: String?
        var id: String { original ?? "new" }
    }
    @State private var editingServer: ServerTarget?
    @State private var name = ""
    @State private var confirmClear = false
    @State private var showTips = false

    var body: some View {
        NavigationStack {
            Form {
                servers

                Section {
                    Picker(L.t("route_preference"), selection: $app.settings.route) {
                        ForEach(RoutePolicy.allCases, id: \.self) { policy in
                            Text(L.t("route_\(policy.rawValue)")).tag(policy)
                        }
                    }
                } footer: {
                    Text(L.t("route_\(app.settings.route.rawValue)_hint"))
                    Text(L.t("lan_route_hint"))
                }

                Section(L.t("settings_this_device")) {
                    if app.devices.unsaved {
                        Text(L.t("devices_unsaved")).foregroundStyle(.red)
                    }
                    VStack(alignment: .leading, spacing: 4) {
                        TextField(L.t("device_name"), text: $name, prompt: Text(AppModel.deviceName(AppSettings())))
                            .disabled(!app.canRenameDevice)
                        Text(L.t(app.canRenameDevice ? "device_name_hint" : "device_name_in_use")).font(.caption).foregroundStyle(Theme.sub)
                    }
                }

                if name.trimmingCharacters(in: .whitespaces) != app.settings.deviceName {
                    Section {
                        Button(L.t("save")) { save() }
                            .disabled(!app.canRenameDevice)
                            .frame(maxWidth: .infinity)
                            .font(.headline)
                    } footer: {
                        Text(L.t("server_restart_note"))
                    }
                }

                Section(L.t("settings_remote")) {
                    Picker(L.t("default_quality"), selection: $app.settings.preset) {
                        ForEach(Preset.allCases) { p in
                            Text(L.t("preset_\(p.rawValue)")).tag(p.rawValue)
                        }
                    }
                    StreamResolutionPicker(selection: $app.settings.resolution)
                    Picker(L.t("codec"), selection: $app.settings.codec) {
                        Text(L.t("codec_auto")).tag("")
                        ForEach(VideoDecoder.decodable) { c in Text(c.label).tag(c.wire) }
                    }
                    Picker(L.t("touch_mode"), selection: $app.settings.touchMode) {
                        Text(L.t("mode_auto")).tag("auto")
                        Text(L.t("mode_trackpad")).tag("trackpad")
                        Text(L.t("mode_touch")).tag("touch")
                    }
                    if UIDevice.current.userInterfaceIdiom == .phone {
                        Picker(L.t("session_orientation"), selection: $app.settings.followPhoneOrientation) {
                            Text(L.t("orientation_remote")).tag(false)
                            Text(L.t("orientation_phone")).tag(true)
                        }
                    }
                    Toggle(isOn: $app.settings.audio) { labeled("play_audio", "play_audio_desc") }
                    Toggle(isOn: $app.settings.avSync) { labeled("av_sync", "av_sync_desc") }
                    Toggle(isOn: $app.settings.navKeys) { labeled("nav_keys", "nav_keys_desc") }
                    Toggle(isOn: $app.settings.localCursor) { labeled("local_cursor", "local_cursor_desc") }
                    Toggle(isOn: $app.settings.doubleTapKeyboard) { labeled("double_tap_keyboard", "double_tap_keyboard_desc") }
                    Button(L.t("show_tips")) { showTips = true }
                }

                Section {
                    Button(role: .destructive) { confirmClear = true } label: {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(L.t("clear_devices"))
                            Text(L.t("clear_devices_desc", app.devices.list.count)).font(.caption).foregroundStyle(Theme.sub)
                        }
                    }
                    .disabled(app.devices.list.isEmpty)
                } header: {
                    Text(L.t("settings_data"))
                } footer: {
                    Text(L.t("data_note"))
                }

                Section {
                    LabeledContent(L.t("version"), value: L.t("version_value", AppModel.version, Native.protocolVersion))
                    if let project = URL(string: "https://github.com/sqlpxc/airhand") {
                        Link(destination: project) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("GitHub").foregroundStyle(Theme.text)
                                Text(project.absoluteString).font(.caption)
                            }
                        }
                    }
                    if app.updater.enabled {
                        // 找到了新版本：打开发布页面（iOS 上只能从那里下载、重新签名后安装）；否则马上检查
                        Button {
                            if app.updater.state.release != nil { app.updater.openPage() } else { app.updater.check() }
                        } label: {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(updateTitle).foregroundStyle(Theme.text)
                                Text(updateStatus).font(.caption).foregroundStyle(updateFailed ? Theme.bad : Theme.sub)
                            }
                        }
                        .disabled(app.updater.state == .checking)
                        Picker(L.t("update_channel"), selection: $app.settings.updateChannel) {
                            ForEach(UpdateChannel.allCases) { c in Text(L.t("update_channel_\(c.rawValue)")).tag(c.rawValue) }
                        }
                        Toggle(isOn: $app.settings.checkUpdates) { labeled("update_auto", "update_auto_desc") }
                    }
                } header: {
                    Text(L.t("settings_about"))
                } footer: {
                    if app.updater.enabled {
                        Text(L.t("update_channel_\(app.settings.updateChannel)_desc") + " " + L.t("update_ios_note"))
                    }
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.bg.ignoresSafeArea())
            .navigationTitle(L.t("tab_settings"))
        }
        .onAppear { name = app.settings.deviceName }
        .sheet(item: $editingServer) { target in ServerEditor(app: app, original: target.original) }
        .onChange(of: app.settings.updateChannel) { _, _ in app.updater.channelChanged() }
        .onChange(of: app.settings.checkUpdates) { _, on in if on { app.updater.autoCheck() } }
        .confirmationDialog(L.t("clear_devices"), isPresented: $confirmClear, titleVisibility: .visible) {
            Button(L.t("delete"), role: .destructive) {
                app.closeSession()
                app.closeTerminals()
                app.devices.clear()
            }
        } message: { Text(L.t("clear_devices_confirm")) }
        .sheet(isPresented: $showTips) { GestureTips(mode: .trackpad).presentationDetents([.large]) }
    }

    private var servers: some View {
        Section {
            if app.settings.relays.isEmpty {
                Text(L.t("server_not_set")).foregroundStyle(Theme.sub)
            }
            ForEach(app.settings.relays) { relay in
                VStack(alignment: .leading, spacing: 6) {
                    Button { editingServer = ServerTarget(original: relay.server) } label: {
                        HStack {
                            VStack(alignment: .leading, spacing: 4) {
                                Text(relay.label).foregroundStyle(Theme.text)
                                if !relay.name.isEmpty {
                                    Text(relay.server).font(.caption).foregroundStyle(Theme.sub)
                                }
                            }
                            Spacer()
                            Image(systemName: "chevron.right").font(.caption).foregroundStyle(Theme.sub)
                        }
                        .frame(minHeight: 44).contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    RelaySharingControl(app: app, relay: relay)
                }
            }
            if app.settings.relays.count < Relay.maxRelays {
                Button { editingServer = ServerTarget(original: nil) } label: { Label(L.t("server_add"), systemImage: "plus") }
            }
        } header: {
            Text(L.t("settings_server"))
        } footer: {
            Text(L.t("server_multi_hint", Relay.maxRelays))
        }
    }

    private var updateTitle: String {
        if let r = app.updater.state.release { return L.t("update_download", r.version) }
        return L.t("update_check")
    }

    private var updateStatus: String {
        switch app.updater.state {
        case .idle: return L.t("update_idle")
        case .checking: return L.t("update_checking")
        case .upToDate: return L.t("update_up_to_date", AppModel.version)
        case .available(let r): return L.t(r.prerelease ? "update_available_pre" : "update_available", r.version)
        case .failed(let detail): return L.t("update_failed", detail)
        }
    }

    private var updateFailed: Bool {
        if case .failed = app.updater.state { return true }
        return false
    }

    private func labeled(_ t: String, _ d: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(L.t(t))
            Text(L.t(d)).font(.caption).foregroundStyle(Theme.sub)
        }
    }

    private func save() {
        guard app.canRenameDevice else { return }
        app.settings.deviceName = name.trimmingCharacters(in: .whitespaces)
        UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
    }
}

/// 设置页的开关和共享页的“停止此服务器”都只改这一项。确认期间广播状态可能已经改变。
struct RelaySharingControl: View {
    let app: AppModel
    let relay: Relay
    var stopOnly = false
    @State private var pending: Change?

    private struct Change: Equatable {
        let enabled: Bool
        let broadcast: String?
        let last: Bool
        let token: String?

        var message: String {
            if enabled { return L.t(broadcast != nil ? "share_enable_live" : "share_enable_next") }
            if broadcast == nil { return L.t("share_disable_next") }
            return L.t(last ? "share_disable_last" : "share_disable_live")
        }
    }

    private func change(_ enabled: Bool, host: HostLive?) -> Change {
        let live = host?.isLive == true
        return Change(enabled: enabled, broadcast: live ? host?.broadcast : nil,
                      last: live && !enabled && app.settings.sharedServers == [relay.server],
                      token: live ? host?.relays[relay.server]?.token : nil)
    }

    var body: some View {
        Group {
            if stopOnly {
                Button(role: .destructive) { pending = change(false, host: app.hostLive) } label: {
                    Label(L.t("share_disable"), systemImage: "stop.circle").frame(maxWidth: .infinity)
                }
                .buttonStyle(SecondaryButtonStyle(tint: Theme.bad))
            } else {
                Toggle(L.t("server_share"), isOn: Binding(get: { relay.share }, set: { enabled in
                    if enabled != relay.share { pending = change(enabled, host: app.hostLive) }
                }))
                .font(.subheadline)
            }
        }
        .accessibilityHint(relay.server)
        .alert(L.t(pending?.enabled == true ? "share_enable" : "share_disable"),
               isPresented: Binding(get: { pending != nil }, set: { if !$0 { pending = nil } }), presenting: pending) { request in
            Button(L.t(request.enabled ? "share_enable" : "share_disable"), role: request.enabled ? nil : .destructive) {
                guard let current = app.settings.relay(relay.server), current.share != request.enabled,
                      request == change(request.enabled, host: HostLive.load()) else {
                    app.show(L.t("share_changed"))
                    return
                }
                app.setSharing(relay.server, enabled: request.enabled, broadcast: request.broadcast, token: request.token)
            }
            Button(L.t("cancel"), role: .cancel) {}
        } message: { request in
            Text(relay.server + "\n\n" + request.message)
        }
    }
}

private extension Relay {
    func hosting(in host: HostLive?) -> Bool {
        guard let host, host.isLive else { return false }
        return share || host.relays[server] != nil
    }
}

private struct ServerEditor: View {
    let app: AppModel
    let original: String?
    @Environment(\.dismiss) private var dismiss
    @State private var address: String
    @State private var fingerprint: String
    @State private var name: String
    @State private var forget = false
    @State private var removing = false

    init(app: AppModel, original: String?) {
        self.app = app
        self.original = original
        let relay = original.flatMap { app.settings.relay($0) }
        _address = State(initialValue: original ?? "")
        _fingerprint = State(initialValue: relay?.fingerprint ?? "")
        _name = State(initialValue: relay?.name ?? "")
    }

    private var old: Relay? { original.flatMap { app.settings.relay($0) } }
    private var inUse: Bool { original.map { app.serverInUse($0) } ?? false }
    private var canonical: String? { Relay.canonicalAddress(address) }
    private var addressError: String? {
        guard let canonical else { return L.t("server_address_invalid") }
        if canonical != original, app.settings.relay(canonical) != nil { return L.t("server_duplicate") }
        return nil
    }
    private var badFp: Bool { Relay.normalizeFp(fingerprint) == nil }
    private var changesConnection: Bool { address != original || fingerprint != old?.fingerprint || forget }
    private var canSave: Bool {
        guard addressError == nil, !badFp else { return false }
        if original == nil { return app.settings.relays.count < Relay.maxRelays }
        guard let old else { return false }
        return !inUse || (!changesConnection && name != old.name)
    }

    var body: some View {
        NavigationStack {
            Form {
                if inUse { Text(L.t("server_in_use")).font(.callout) }
                TextField(L.t("server_name"), text: $name)
                    .onChange(of: name) { name = String(name.prefix(Relay.maxName)) }
                Section(L.t("server_address")) {
                    TextField(L.t("server_address"), text: $address, prompt: Text("relay.example.com:4433"))
                        .textInputAutocapitalization(.never).autocorrectionDisabled().keyboardType(.URL).disabled(inUse)
                    if let addressError, !address.isEmpty { Text(addressError).font(.caption).foregroundStyle(Theme.bad) }
                    if let original, let canonical, canonical != original, addressError == nil {
                        Text(L.t("server_replace_warning")).font(.footnote).foregroundStyle(Theme.warn)
                    }
                }
                Section {
                    TextField(L.t("server_fingerprint"), text: $fingerprint, axis: .vertical)
                        .textInputAutocapitalization(.never).autocorrectionDisabled().font(.callout.monospaced()).disabled(inUse)
                    if badFp {
                        Text(L.t("fingerprint_invalid")).font(.caption).foregroundStyle(Theme.bad)
                    } else if let learned = old?.verified, canonical == original, Relay.normalizeFp(fingerprint) == "" {
                        Text(L.t("fingerprint_learned", learned)).font(.caption).textSelection(.enabled)
                        Toggle(L.t("server_forget"), isOn: $forget).disabled(inUse)
                        if forget { Text(L.t("server_forget_warning")).font(.footnote).foregroundStyle(Theme.warn) }
                    }
                } header: {
                    Text(L.t("server_fingerprint"))
                } footer: {
                    Text(L.t("fingerprint_hint"))
                }
                if let original, let old {
                    if canonical == original, !old.hosting(in: app.hostLive) {
                        OfflineRelayAccess(app: app, server: original)
                    }
                    Button(L.t("server_remove"), role: .destructive) { removing = true }
                        .disabled(inUse)
                        .confirmationDialog(L.t("server_remove"), isPresented: $removing, titleVisibility: .visible) {
                            Button(L.t("server_remove"), role: .destructive) {
                                guard !inUse, !old.hosting(in: HostLive.load()) else { return }
                                app.settings.removeRelay(original)
                                dismiss()
                            }
                        } message: { Text(L.t("server_remove_text", original)) }
                }
            }
            .navigationTitle(L.t(original == nil ? "server_add" : "server_edit"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button(L.t("cancel")) { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button(L.t("save")) {
                        guard canSave, !changesConnection || old?.hosting(in: HostLive.load()) != true else { return }
                        app.settings.setRelay(original: original, address: address, fingerprint: fingerprint, name: name, forget: forget)
                        dismiss()
                    }.disabled(!canSave)
                }
            }
        }
    }
}

/// 离线时只提供重置和撤销授权，不能把文件里记住的控制码当成在线凭据。
private struct OfflineRelayAccess: View {
    let app: AppModel
    let server: String
    @State private var hasCode = false
    @State private var paired = 0
    @State private var confirmNewCode = false
    @State private var confirmForget = false

    private func refresh() {
        hasCode = SavedHostCode.load(server) != nil
        paired = PairingFile.pairedCount(server)
    }

    private var offline: Bool {
        app.settings.relay(server)?.hosting(in: HostLive.load()) == false
    }

    var body: some View {
        Section(L.t("tab_share")) {
            if hasCode {
                Button(L.t("share_new_code")) { confirmNewCode = true }
                    .confirmationDialog(L.t("share_new_code_title"), isPresented: $confirmNewCode, titleVisibility: .visible) {
                        Button(L.t("share_new_code"), role: .destructive) {
                            guard offline else { return }
                            app.newHostCode(server)
                            refresh()
                        }
                    } message: { Text(server + "\n\n" + L.t("share_new_code_text")) }
            } else {
                Text(L.t("settings_no_code")).foregroundStyle(Theme.sub)
            }
            if paired > 0 {
                Button(L.t("share_forget_paired", paired)) { confirmForget = true }
                    .confirmationDialog(L.t("share_forget_paired_title"), isPresented: $confirmForget, titleVisibility: .visible) {
                        Button(L.t("forget"), role: .destructive) {
                            guard offline else { return }
                            app.forgetPaired(server)
                            refresh()
                        }
                    } message: { Text(server + "\n\n" + L.t("share_forget_paired_text")) }
            } else {
                Text(L.t("settings_paired_none")).foregroundStyle(Theme.sub)
            }
        }
        .onAppear(perform: refresh)
    }
}
