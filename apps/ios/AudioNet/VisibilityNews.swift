import Foundation

/// What to say about devices becoming visible or no longer visible: each
/// change once, in the words the notifications use. It compares what was
/// last said with how things are once they have settled, so a device that
/// drops out and comes straight back is not mentioned at all.
struct VisibilityNews {
    /// Per account, the devices last known to the listener (id: name).
    private var known: [String: [String: String]] = [:]

    func follows(_ account: String) -> Bool { known[account] != nil }

    /// An account's first list: nothing to say about it.
    mutating func begin(_ account: String, devices: [String: String]) {
        known[account] = devices
    }

    /// Signed out or stopped: its devices leaving the list is no news.
    mutating func forget(_ account: String) {
        known[account] = nil
    }

    /// The sentences to say now that `current` (per account, id: name) is
    /// the settled state. A computer in several accounts has an id in each,
    /// so a name is mentioned once, and "no longer visible" only when no
    /// account lists it any more.
    mutating func settle(_ current: [String: [String: String]]) -> [String] {
        let before = known
        for account in known.keys { known[account] = current[account] ?? [:] }
        let namesBefore = Set(before.values.flatMap(\.values))
        let namesNow = Set(known.values.flatMap(\.values))
        var gone: Set<String> = [], new: Set<String> = []
        for (account, devices) in known {
            let old = before[account] ?? [:]
            for (id, name) in old where devices[id] == nil && !namesNow.contains(name) { gone.insert(name) }
            for (id, name) in devices where old[id] == nil && !namesBefore.contains(name) { new.insert(name) }
        }
        return gone.sorted().map { "\($0) is no longer visible." }
            + new.sorted().map { "\($0) is now visible." }
    }
}
