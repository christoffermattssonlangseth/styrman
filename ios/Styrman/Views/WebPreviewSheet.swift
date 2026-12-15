import SwiftUI
import UniformTypeIdentifiers
import WebKit

struct WebPreviewSheet: View {
    let target: WebPreviewURL
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss
    @State private var browser: WebPreviewBrowser?
    @State private var screenshot: Screenshot?
    @State private var takingScreenshot = false
    @State private var screenshotFailed = false

    private struct Screenshot: Identifiable {
        let id = UUID()
        let png: Data
    }

    var body: some View {
        NavigationStack {
            Group {
                if let browser {
                    WebPreviewSurface(webView: browser.webView)
                        .overlay {
                            if let error = browser.error {
                                ContentUnavailableView("Couldn’t load the preview", systemImage: "network.slash",
                                                       description: Text(verbatim: error))
                                    .background(.background)
                            } else if browser.loading {
                                ProgressView()
                                    .padding(12)
                                    .background(.regularMaterial, in: Capsule())
                                    .allowsHitTesting(false)
                            }
                        }
                } else {
                    ProgressView()
                }
            }
            .navigationTitle(browser?.hostAndPort ?? target.hostAndPort)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
                }
                ToolbarItemGroup(placement: .bottomBar) {
                    Button { browser?.webView.goBack() } label: { Image(systemName: "chevron.left") }
                        .accessibilityLabel("Go back")
                        .disabled(browser?.canGoBack != true)
                    Button { browser?.webView.goForward() } label: { Image(systemName: "chevron.right") }
                        .accessibilityLabel("Go forward")
                        .disabled(browser?.canGoForward != true)
                    Spacer()
                    Button { browser?.reload() } label: { Image(systemName: "arrow.clockwise") }
                        .accessibilityLabel("Reload")
                        .disabled(browser?.ready != true)
                    Button(action: takeScreenshot) { Image(systemName: "camera") }
                        .accessibilityLabel("Share screenshot")
                        .disabled(browser?.canSnapshot != true || takingScreenshot)
                }
            }
            .sheet(item: $screenshot) { image in
                TaskShareSheet(data: image.png, name: "Web Preview.png", type: .png)
            }
            .alert("Couldn’t take a screenshot", isPresented: $screenshotFailed) {
                Button("OK", role: .cancel) {}
            }
        }
        .task {
            guard browser == nil else { return }
            let browser = WebPreviewBrowser(target: target, connection: connection)
            self.browser = browser
            await browser.start()
        }
    }

    private func takeScreenshot() {
        guard let browser else { return }
        takingScreenshot = true
        Task {
            defer { takingScreenshot = false }
            do {
                let image = try await browser.webView.takeSnapshot(configuration: nil)
                guard let png = image.pngData() else { throw CocoaError(.fileWriteUnknown) }
                screenshot = Screenshot(png: png)
            } catch {
                screenshotFailed = true
            }
        }
    }
}

private struct WebPreviewSurface: UIViewRepresentable {
    let webView: WKWebView

    func makeUIView(context: Context) -> WKWebView { webView }
    func updateUIView(_ view: WKWebView, context: Context) {}
    static func dismantleUIView(_ view: WKWebView, coordinator: ()) { view.stopLoading() }
}

@MainActor @Observable
private final class WebPreviewBrowser: NSObject, WKNavigationDelegate {
    private let handler: WebPreviewSchemeHandler
    let webView: WKWebView
    private var target: WebPreviewURL
    private var redirects = 0
    private(set) var ready = false
    private(set) var error: String?
    private(set) var loading = true
    private(set) var hostAndPort: String
    private(set) var canGoBack = false
    private(set) var canGoForward = false
    var canSnapshot: Bool { ready && !loading && error == nil }

    init(target: WebPreviewURL, connection: DaemonConnection) {
        self.target = target
        hostAndPort = target.hostAndPort
        handler = WebPreviewSchemeHandler(connection: connection)
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.setURLSchemeHandler(handler, forURLScheme: WebPreviewURL.scheme)
        webView = WKWebView(frame: .zero, configuration: config)
        super.init()
        webView.navigationDelegate = self
        webView.allowsLinkPreview = false
    }

    func start() async {
        // Direct browser requests cannot bypass the scheme handler, including
        // fetches and WebSockets addressed to the daemon's HTTP origin.
        let rules = """
        [
            {"trigger":{"url-filter":"^https?://"},"action":{"type":"block"}},
            {"trigger":{"url-filter":"^wss?://"},"action":{"type":"block"}}
        ]
        """
        do {
            guard let rules = try await WKContentRuleListStore.default().compileContentRuleList(
                forIdentifier: "StyrmanWebPreview", encodedContentRuleList: rules
            ) else { throw URLError(.cannotLoadFromNetwork) }
            try Task.checkCancellation()
            webView.configuration.userContentController.add(rules)
            ready = true
            webView.load(URLRequest(url: target.url))
        } catch {
            loading = false
            self.error = "Couldn’t isolate the preview."
        }
    }

    func reload() {
        redirects = 0
        if error == nil, webView.reload() != nil { return }
        webView.load(URLRequest(url: target.url))
    }

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void) {
        guard let url = action.request.url else {
            decisionHandler(.cancel)
            return
        }
        let topLevel = action.targetFrame?.isMainFrame != false
        if let page = WebPreviewURL(schemeURL: url), action.targetFrame != nil {
            if topLevel {
                target = page
                handler.documentURL = page.resourceURL
                hostAndPort = page.hostAndPort
                error = nil
                if action.navigationType != .other { redirects = 0 }
            }
            decisionHandler(.allow)
            return
        }
        decisionHandler(.cancel)
        if topLevel, let preview = WebPreviewURL(schemeURL: url) ?? WebPreviewURL(httpURL: url) {
            var request = action.request
            request.url = preview.url
            webView.load(request)
        }
    }

    func webView(_ webView: WKWebView, decidePolicyFor navigation: WKNavigationResponse,
                 decisionHandler: @escaping @MainActor (WKNavigationResponsePolicy) -> Void) {
        guard navigation.isForMainFrame, let response = navigation.response as? HTTPURLResponse,
              WebPreviewSchemeHandler.redirectStatuses.contains(response.statusCode),
              let location = response.value(forHTTPHeaderField: "Location"),
              let url = URL(string: location), WebPreviewURL(schemeURL: url) != nil else {
            decisionHandler(.allow)
            return
        }
        decisionHandler(.cancel)
        // WebKit exposes no public redirect callback on a scheme task. Start a
        // new document navigation so its URL, history and relative URLs agree.
        guard redirects < WebPreviewSchemeHandler.redirectLimit else {
            showFailure("The page redirected too many times.")
            return
        }
        redirects += 1
        webView.load(URLRequest(url: url))
    }

    func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
        loading = true
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        redirects = 0
        updateNavigation()
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: any Error) {
        failed(error)
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: any Error) {
        failed(error)
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        showFailure("The web page closed unexpectedly. Reload to try again.")
    }

    private func failed(_ error: any Error) {
        let failure = error as NSError
        // A replaced navigation reports cancellation or a policy interruption.
        guard !(failure.domain == NSURLErrorDomain && failure.code == NSURLErrorCancelled),
              !(failure.domain == "WebKitErrorDomain" && failure.code == 102) else { return }
        showFailure(error.localizedDescription)
    }

    private func showFailure(_ message: String) {
        error = message
        updateNavigation()
    }

    private func updateNavigation() {
        loading = false
        canGoBack = webView.canGoBack
        canGoForward = webView.canGoForward
    }
}

@MainActor
private final class WebPreviewSchemeHandler: NSObject, WKURLSchemeHandler {
    static let redirectLimit = 8
    static let redirectStatuses: Set<Int> = [301, 302, 303, 307, 308]
    private static let responseHeaders = [
        "Content-Type", "Content-Length", "Cache-Control", "ETag", "Last-Modified",
        "Content-Range", "Accept-Ranges", "X-Content-Type-Options"
    ]
    // Keep requests from a single page below the daemon's eight in-flight limit.
    private let concurrency = 6
    private let connection: DaemonConnection
    private var pending: [(task: any WKURLSchemeTask, isDocument: Bool)] = []
    private var running: [ObjectIdentifier: Task<Void, Never>] = [:]
    var documentURL: URL?

    init(connection: DaemonConnection) { self.connection = connection }

    func webView(_ webView: WKWebView, start task: any WKURLSchemeTask) {
        let target = task.request.url.flatMap(WebPreviewURL.init(schemeURL:))
        let isDocument = documentURL != nil && target?.resourceURL == documentURL
        if isDocument { documentURL = nil }
        pending.append((task, isDocument))
        startPending()
    }

    func webView(_ webView: WKWebView, stop task: any WKURLSchemeTask) {
        let id = ObjectIdentifier(task)
        pending.removeAll { ObjectIdentifier($0.task) == id }
        running.removeValue(forKey: id)?.cancel()
        startPending()
    }

    private func startPending() {
        while running.count < concurrency && !pending.isEmpty {
            let (task, isDocument) = pending.removeFirst()
            let id = ObjectIdentifier(task)
            running[id] = Task { [weak self] in
                await self?.serve(task, id: id, isDocument: isDocument)
            }
        }
    }

    private func serve(_ task: any WKURLSchemeTask, id: ObjectIdentifier, isDocument: Bool) async {
        defer {
            running.removeValue(forKey: id)
            startPending()
        }
        do {
            guard let url = task.request.url, let start = WebPreviewURL(schemeURL: url) else {
                throw URLError(.unsupportedURL)
            }
            let reply = try await load(task.request, target: start, isDocument: isDocument)
            try Task.checkCancellation()
            task.didReceive(reply.response)
            if !reply.body.isEmpty { task.didReceive(reply.body) }
            task.didFinish()
        } catch {
            if !Task.isCancelled { task.didFailWithError(error) }
        }
    }

    private func load(_ request: URLRequest, target start: WebPreviewURL,
                      isDocument: Bool) async throws -> (body: Data, response: HTTPURLResponse) {
        var target = start
        for _ in 0...Self.redirectLimit {
            try Task.checkCancellation()
            let (body, response) = try await connection.previewHTTP(request, target: target)
            if Self.redirectStatuses.contains(response.statusCode),
               let location = response.value(forHTTPHeaderField: "Location") {
                guard let next = target.redirected(location: location, portHeader: response.value(forHTTPHeaderField: "X-Styr-Preview-Port")) else {
                    return try plainResponse(url: target.url, status: 502, message: "The page redirected outside the preview.")
                }
                if isDocument {
                    return try responseForPage(url: target.url, status: response.statusCode, body: Data(),
                                               headers: ["Location": next.url.absoluteString, "Content-Type": "text/plain"])
                }
                target = next
                continue
            }
            if let message = WebPreviewURL.daemonError(response, body: body) {
                return try plainResponse(url: target.url, status: response.statusCode, message: message)
            }
            let headers = Self.responseHeaders.reduce(into: [String: String]()) { headers, name in
                headers[name] = response.value(forHTTPHeaderField: name)
            }
            return try responseForPage(url: target.url, status: response.statusCode, body: body, headers: headers)
        }
        return try plainResponse(url: start.url, status: 502, message: "The page redirected too many times.")
    }

    private func plainResponse(url: URL, status: Int, message: String) throws -> (Data, HTTPURLResponse) {
        try responseForPage(url: url, status: status, body: Data(message.utf8),
                            headers: ["Content-Type": "text/plain; charset=utf-8", "Cache-Control": "no-store"])
    }

    private func responseForPage(url: URL, status: Int, body: Data,
                                 headers: [String: String]) throws -> (Data, HTTPURLResponse) {
        var headers = headers
        headers["Content-Security-Policy"] = "default-src styr-preview: data: blob: 'unsafe-inline' 'unsafe-eval'; object-src 'none'"
        guard let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1", headerFields: headers) else {
            throw URLError(.badServerResponse)
        }
        return (body, response)
    }
}
