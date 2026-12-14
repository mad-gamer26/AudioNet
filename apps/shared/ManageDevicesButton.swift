import SwiftUI

/// Opens the web client's Manage Devices (rename and remove devices). One
/// button for all accounts; only with accounts on different servers does it
/// ask which server.
struct ManageDevicesButton: View {
    let title: String
    let accounts: [Account]
    @Environment(\.openURL) private var openURL

    var body: some View {
        let servers = Self.servers(accounts)
        Group {
            if servers.count > 1 {
                Menu(title) {
                    ForEach(servers, id: \.self) { s in
                        Button { open(s) } label: { Text(verbatim: URL(string: s)?.host() ?? s) }
                    }
                }
            } else {
                Button(title) { if let s = servers.first { open(s) } }
            }
        }
        .accessibilityIdentifier("manageDevices")
    }

    /// Each server once, in account order.
    static func servers(_ accounts: [Account]) -> [String] {
        var seen: Set<String> = []
        return accounts.map { $0.serverUrl.trimmingCharacters(in: CharacterSet(charactersIn: "/")) }
            .filter { seen.insert($0.lowercased()).inserted }
    }

    private func open(_ server: String) {
        if let url = URL(string: server + "/?manage") { openURL(url) }
    }
}
