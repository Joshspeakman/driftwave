import AppKit
import Foundation
import Observation
import ShortwaveCore
import UniformTypeIdentifiers
import UserNotifications

enum Page: String, Hashable, CaseIterable, Identifiable {
    case library, discover, search, settings
    var id: String { rawValue }
    /// The pages at the top of the navigation pane (Settings sits at the bottom).
    static let main: [Page] = [.library, .discover, .search]
    var title: String {
        switch self {
        case .library: "Library"
        case .discover: "Discover"
        case .search: "Search"
        case .settings: "Settings"
        }
    }
    var symbol: String {
        switch self {
        case .library: "books.vertical"
        case .discover: "globe"
        case .search: "magnifyingglass"
        case .settings: "gearshape"
        }
    }
    var shortcut: String {
        switch self {
        case .library: " (⌘1)"
        case .discover: " (⌘2)"
        case .search: " (⌘F)"
        case .settings: " (⌘,)"
        }
    }
}

@Observable @MainActor
final class AppModel {
    let settings = Preferences()
    let paths = AppPaths(appFolder: Diagnostics.isTestRun ? "ShortwaveTestRun" : "Shortwave")
    let api = RadioBrowser()
    let images: ImageStore
    let player: Player

    var page: Page = .library
    /// Bumped to move keyboard focus to the search field (⌘F while on Search).
    var searchFocusRequest = 0
    private(set) var library: [Station] = []
    var showPlayer = true

    /// Result of an import or export, shown as an alert.
    struct Notice: Identifiable {
        let id = UUID()
        let title: String
        let message: String
    }
    var notice: Notice?
    /// Opens a window by scene id; set by the menu commands, which have SwiftUI's openWindow action.
    @ObservationIgnored var openWindowByID: ((String) -> Void)?

    // Sheets
    var detailStation: Station?
    var detailTrack: Track?
    var showingAddStation = false
    var editingStation: Station?

    // Discover
    var popular: [Station] = []
    var trending: [Station] = []
    var randomStations: [Station] = []
    var discoverLoading = false
    var discoverError: String?

    // Search
    var search = RadioBrowser.Search()
    var searchResults: [Station] = []
    var searchLoading = false
    var searchError: String?
    var countries: [RadioBrowser.Facet] = []
    var languages: [RadioBrowser.Facet] = []
    var tags: [RadioBrowser.Facet] = []
    @ObservationIgnored private var searchTask: Task<Void, Never>?

    init() {
        CrashSession.watchIfAsked()   // the crash log's watcher, when this process is one (it never returns then)
        images = ImageStore(paths: paths)
        player = Player(settings: settings, paths: paths, api: api)
        library = LibraryFile.load(from: paths.library)
        player.artworkProvider = { [images] station in images.cached(for: station) }
        player.onShowTrack = { [weak self] t in if self?.detailTrack == nil { self?.detailTrack = t } }
        player.stationNeighbours = { [weak self] station, delta in self?.neighbour(of: station, delta: delta) }
        if let id = settings.lastStationID, let s = library.first(where: { $0.id == id }) {
            player.restore(s)
            Task { await images.load(for: s); player.updateNowPlaying() }
        }
        Task { await refreshLibrary() }
        let s = settings   // the crash log: the last run's crash, then this run noted (CrashLog.swift)
        CrashSession.begin(enabled: s.crashLog) { "recording \(s.recordingMode.rawValue), background playback \(s.backgroundPlayback ? "on" : "off"), theme \(s.theme.rawValue)" }
        if Diagnostics.startMuted { player.isMuted = true }
        Diagnostics.log("launch testRun=\(Diagnostics.isTestRun) muted=\(player.isMuted)")
        if let p = Diagnostics.startPage.flatMap(Page.init(rawValue:)) { page = p }
        if let q = Diagnostics.searchText { search.name = q; searchChanged() }
        if let path = Diagnostics.importStations {
            do {
                let r = try importStations(from: URL(fileURLWithPath: path))
                Diagnostics.log("imported added=\(r.added.count) present=\(r.alreadyPresent) unreadable=\(r.unreadable) covers=\(r.newCovers.count)")
            } catch {
                Diagnostics.log("import failed: \(error.localizedDescription)")
            }
        }
        if let path = Diagnostics.exportStations {
            do {
                try exportStations(to: URL(fileURLWithPath: path))
                Diagnostics.log("exported \(library.count) stations to \(path)")
            } catch {
                Diagnostics.log("export failed: \(error.localizedDescription)")
            }
        }
        DispatchQueue.main.async {
            self.settings.theme.apply()
            Screenshot.scheduleIfAsked { [weak self] in self?.openWindowByID?("main") }
            // SwiftUI doesn't always present the main window at launch (seen with copies started
            // from a script); make sure it's there.
            self.ensureMainWindow(attempt: 0)
            if Diagnostics.openMiniPlayer {
                DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { [weak self] in self?.openWindowByID?("mini") }
            }
            if Diagnostics.openAddStation { self.showingAddStation = true }
        }
        if let seconds = Diagnostics.quitAfter {
            DispatchQueue.main.asyncAfter(deadline: .now() + seconds) { NSApp.terminate(nil) }
        }
        if let url = Diagnostics.playURL {
            player.select(Station.local(name: "Test Stream", streamURL: url))
        }
    }

    /// Opens the main window if SwiftUI didn't. The open action exists only once the menu commands
    /// have been built, so this checks every half second for up to 10 seconds.
    private func ensureMainWindow(attempt: Int) {
        guard attempt < 20 else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in
            guard let self else { return }
            if NSApp.windows.contains(where: { $0.isVisible && $0.identifier?.rawValue.contains("main") == true }) { return }
            if let open = self.openWindowByID {
                Diagnostics.log("opening the main window")
                open("main")
            } else if attempt == 0 {
                // The menu commands (and with them the open action) are built when the app becomes
                // active, which a copy started from a script isn't.
                NSApp.activate()
            }
            self.ensureMainWindow(attempt: attempt + 1)
        }
    }

    // MARK: Library

    var sortedLibrary: [Station] { library.sorted(by: settings.librarySorting, ascending: settings.libraryAscending) }

    func isInLibrary(_ s: Station) -> Bool { library.contains { $0.id == s.id } }

    func libraryVersion(of s: Station) -> Station { library.first { $0.id == s.id } ?? s }

    func addToLibrary(_ s: Station) {
        guard !isInLibrary(s) else { return }
        library.append(s)
        saveLibrary()
    }

    func removeFromLibrary(_ s: Station) {
        if let cover = library.first(where: { $0.id == s.id })?.customCover {
            try? FileManager.default.removeItem(at: paths.covers.appendingPathComponent(cover))
        }
        library.removeAll { $0.id == s.id }
        saveLibrary()
    }

    func update(_ s: Station) {
        if let i = library.firstIndex(where: { $0.id == s.id }) { library[i] = s; saveLibrary() }
        if detailStation?.id == s.id { detailStation = s }
        images.invalidate(s)
    }

    func toggleLibrary(_ s: Station) {
        if isInLibrary(s) { removeFromLibrary(s) } else { addToLibrary(s) }
    }

    /// Copies an image into the covers folder and uses it as the station's cover.
    func setCover(_ s: Station, from url: URL?) {
        var station = libraryVersion(of: s)
        if let old = station.customCover { try? FileManager.default.removeItem(at: paths.covers.appendingPathComponent(old)) }
        station.customCover = nil
        if let url, let image = NSImage(contentsOf: url), let png = ImageStore.pngData(image, maxSide: 512) {
            try? FileManager.default.createDirectory(at: paths.covers, withIntermediateDirectories: true)
            let name = UUID().uuidString + ".png"
            if (try? png.write(to: paths.covers.appendingPathComponent(name))) != nil { station.customCover = name }
        }
        update(station)
    }

    // MARK: Import and export (docs/STATION-EXCHANGE.md)

    static var appDescription: String {
        let info = Bundle.main.infoDictionary ?? [:]
        let version = info["CFBundleShortVersionString"] as? String ?? "dev"
        let branch = info["ShortwaveBranch"] as? String ?? ""
        let commit = info["ShortwaveCommit"] as? String ?? ""
        let build = [branch, commit].filter { !$0.isEmpty }.joined(separator: " ")
        return "Shortwave for macOS \(version)" + (build.isEmpty ? "" : " (\(build))")
    }

    /// Writes the whole library, with custom covers, to an exchange file.
    func exportStations(to url: URL) throws {
        let data = try StationExchange.encode(sortedLibrary, app: Self.appDescription) { [paths] name in
            try? Data(contentsOf: paths.covers.appendingPathComponent(name))
        }
        try data.write(to: url, options: .atomic)
    }

    /// Adds the stations from an exchange file (or a library.json) that the library doesn't have.
    @discardableResult
    func importStations(from url: URL) throws -> StationExchange.MergeResult {
        let contents = try StationExchange.decode(try Data(contentsOf: url))
        var result = StationExchange.merge(contents, into: library) { UUID().uuidString }
        if !result.newCovers.isEmpty {
            try? FileManager.default.createDirectory(at: paths.covers, withIntermediateDirectories: true)
        }
        for (name, data) in result.newCovers where (try? data.write(to: paths.covers.appendingPathComponent(name))) == nil {
            // Couldn't store the cover: fall back to the station's favicon.
            if let i = result.library.firstIndex(where: { $0.customCover == name }) { result.library[i].customCover = nil }
        }
        if !result.added.isEmpty {
            library = result.library
            saveLibrary()
            Task { await refreshLibrary() }
        }
        return result
    }

    func chooseExportFile() {
        guard !library.isEmpty else {
            notice = Notice(title: "Nothing to Export", message: "Your library is empty.")
            return
        }
        let panel = NSSavePanel()
        panel.nameFieldStringValue = StationExchange.defaultFileName
        panel.allowedContentTypes = [.json]
        panel.canCreateDirectories = true
        panel.message = "Export your saved stations to open them in Shortwave on another Mac or on Windows."
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do {
            try exportStations(to: url)
            notice = Notice(title: "Stations Exported",
                            message: "\(library.count) \(library.count == 1 ? "station was" : "stations were") saved to “\(url.lastPathComponent)”. Open it with Import Stations… in Shortwave on another computer.")
        } catch {
            notice = Notice(title: "Couldn’t Export Stations", message: error.localizedDescription)
        }
    }

    func chooseImportFile() {
        let panel = NSOpenPanel()
        panel.allowedContentTypes = [.json]
        panel.canChooseDirectories = false
        panel.message = "Choose a station file exported from Shortwave on a Mac or on Windows."
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do {
            let r = try importStations(from: url)
            var parts: [String] = []
            parts.append(r.added.isEmpty ? "No new stations." : "\(r.added.count) \(r.added.count == 1 ? "station was" : "stations were") added to your library.")
            if r.alreadyPresent > 0 { parts.append("\(r.alreadyPresent) \(r.alreadyPresent == 1 ? "was" : "were") already there.") }
            if r.unreadable > 0 { parts.append("\(r.unreadable) couldn’t be read.") }
            notice = Notice(title: r.added.isEmpty ? "Nothing Imported" : "Stations Imported", message: parts.joined(separator: " "))
            if !r.added.isEmpty { page = .library }
        } catch {
            notice = Notice(title: "Couldn’t Import Stations", message: error.localizedDescription)
        }
    }

    private func saveLibrary() {
        try? LibraryFile.save(library, to: paths.library)
    }

    /// Refresh public stations from the database; mark those it no longer knows as orphaned.
    func refreshLibrary() async {
        let ids = library.filter { !$0.isLocal }.map(\.id)
        guard !ids.isEmpty, let fresh = try? await api.stations(byUUIDs: ids) else { return }
        let byID = Dictionary(fresh.map { ($0.id, $0) }, uniquingKeysWith: { a, _ in a })
        let asked = Set(ids)
        var changed = false
        library = library.map { s in
            // Stations added while the request was out (an import) weren't asked about: leave them
            // to their own refresh rather than calling them orphaned.
            guard !s.isLocal, asked.contains(s.id) else { return s }
            if let f = byID[s.id] {
                let r = s.refreshed(from: f)
                if r != s { changed = true }
                return r
            }
            if !s.isOrphaned { changed = true }
            var o = s; o.isOrphaned = true; return o
        }
        if changed { saveLibrary() }
    }

    private func neighbour(of station: Station, delta: Int) -> Station? {
        let list = sortedLibrary
        guard !list.isEmpty else { return nil }
        guard let i = list.firstIndex(where: { $0.id == station.id }) else { return list.first }
        return list[(i + delta + list.count) % list.count]
    }

    // MARK: Playback

    func play(_ s: Station) {
        player.select(libraryVersion(of: s))
        Task { await images.load(for: s); player.updateNowPlaying() }
    }

    // MARK: Discover

    func loadDiscover(force: Bool = false) async {
        guard force || popular.isEmpty, !discoverLoading else { return }
        discoverLoading = true
        discoverError = nil
        defer { discoverLoading = false }
        let cc = settings.discoverCountry
        do {
            async let p = api.popular(countryCode: cc)
            async let t = api.trending()
            async let r = api.random(countryCode: cc)
            (popular, trending, randomStations) = try await (p, t, r)
        } catch {
            discoverError = error.localizedDescription
        }
    }

    // MARK: Search

    func loadFacets() async {
        guard countries.isEmpty else { return }
        async let c = try? api.countries()
        async let l = try? api.languages()
        async let t = try? api.tags()
        countries = await c ?? []
        languages = await l ?? []
        tags = await t ?? []
    }

    func searchChanged() {
        searchTask?.cancel()
        let query = search
        guard !query.isEmpty else {
            searchResults = []
            searchLoading = false
            searchError = nil
            return
        }
        searchLoading = true
        searchTask = Task {
            try? await Task.sleep(for: .milliseconds(350))
            guard !Task.isCancelled else { return }
            do {
                let results = try await api.search(query)
                guard !Task.isCancelled else { return }
                searchResults = results
                searchError = nil
                if Diagnostics.openFirstResult, detailStation == nil { detailStation = results.first }
            } catch {
                guard !Task.isCancelled else { return }
                searchError = error.localizedDescription
            }
            searchLoading = false
        }
    }

    // MARK: Settings side effects

    func setNotifications(_ on: Bool) {
        settings.notifications = on
        guard on else { return }
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { granted, _ in
            if !granted { DispatchQueue.main.async { MainActor.assumeIsolated { self.settings.notifications = false } } }
        }
    }

    func chooseTrackDirectory() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.prompt = "Choose"
        panel.directoryURL = settings.trackDirectory
        if panel.runModal() == .OK, let url = panel.url { settings.trackDirectory = url }
    }

    func chooseImage() -> URL? {
        let panel = NSOpenPanel()
        panel.allowedContentTypes = [.image]
        panel.canChooseDirectories = false
        return panel.runModal() == .OK ? panel.url : nil
    }
}
