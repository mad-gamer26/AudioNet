import SwiftUI

/// Opens the web client (where devices are renamed and removed, among other
/// things). One button for these accounts; only when they are on different
/// servers does it ask which server.
struct OpenWebClientButton: View {
    let accounts: [Account]
    @Environment(\.openURL) private var openURL

    var body: some View {
        let servers = Self.servers(accounts)
        Group {
            if servers.count > 1 {
                Menu("Open Web Client") {
                    ForEach(servers, id: \.self) { s in
                        Button { open(s) } label: { Text(verbatim: URL(string: s)?.host() ?? s) }
                    }
                }
            } else {
                Button("Open Web Client") { if let s = servers.first { open(s) } }
            }
        }
        .accessibilityIdentifier("openWebClient")
    }

    /// Each server once, in account order.
    static func servers(_ accounts: [Account]) -> [String] {
        var seen: Set<String> = []
        return accounts.map { $0.serverUrl.trimmingCharacters(in: CharacterSet(charactersIn: "/")) }
            .filter { seen.insert($0.lowercased()).inserted }
    }

    private func open(_ server: String) {
        if let url = URL(string: server + "/") { openURL(url) }
    }
}
