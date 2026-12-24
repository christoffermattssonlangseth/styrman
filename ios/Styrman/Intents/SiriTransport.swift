// Siri's HTTP calls. App Transport Security refuses plain HTTP to the Mac's bare
// Tailscale address (the fallback when its name doesn't lead there), so those go
// over Network.framework, which ATS doesn't cover. Tailscale encrypts them.

import Foundation
import Network

enum SiriTransport {
    static func data(for request: URLRequest) async throws -> (Data, URLResponse) {
        guard let url = request.url, isDirect(url) else {
            return try await URLSession.shared.data(for: request)
        }
        return try await direct(request)
    }

    /// `url` is an `http://` form of a bare Tailscale address.
    static func isDirect(_ url: URL) -> Bool {
        var c = URLComponents(url: url, resolvingAgainstBaseURL: false)
        guard c?.scheme == "http" else { return false }
        c?.scheme = "ws"
        return c?.url.map(DaemonConnection.isTailscaleIP) ?? false
    }

    /// One HTTP/1.1 request on its own connection, to whatever `request` names.
    static func direct(_ request: URLRequest) async throws -> (Data, URLResponse) {
        guard let url = request.url, let host = url.host(),
              let port = NWEndpoint.Port(rawValue: UInt16(clamping: url.port ?? 80)) else {
            throw URLError(.badURL)
        }
        let connection = NWConnection(host: NWEndpoint.Host(host), port: port, using: .tcp)
        let queue = DispatchQueue(label: "styrman.siri.http")
        // Cancelling the connection ends whatever is waiting on it.
        let deadline = DispatchWorkItem { connection.cancel() }
        queue.asyncAfter(deadline: .now() + request.timeoutInterval, execute: deadline)
        defer {
            deadline.cancel()
            connection.cancel()
        }
        return try await withTaskCancellationHandler {
            connection.start(queue: queue)
            try await send(message(request, url: url, host: host, port: port.rawValue), on: connection)
            var received = Data()
            while true {
                let (chunk, finished) = try await receive(on: connection)
                received.append(chunk)
                if let (status, body) = parse(received, finished: finished),
                   let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1",
                                                  headerFields: nil) {
                    return (body, response)
                }
                if finished || received.count > 1 << 20 { throw URLError(.badServerResponse) }
            }
        } onCancel: {
            connection.cancel()
        }
    }

    private static func message(_ request: URLRequest, url: URL, host: String, port: UInt16) -> Data {
        var target = url.path(percentEncoded: true)
        if let query = url.query(percentEncoded: true) { target += "?\(query)" }
        var head = "\(request.httpMethod ?? "GET") \(target) HTTP/1.1\r\nHost: \(host):\(port)\r\nConnection: close\r\n"
        for (name, value) in request.allHTTPHeaderFields ?? [:] {
            head += "\(name): \(value)\r\n"
        }
        let body = request.httpBody ?? Data()
        head += "Content-Length: \(body.count)\r\n\r\n"
        return Data(head.utf8) + body
    }

    /// The status and body once all of it is here (`finished`: the Mac closed).
    static func parse(_ data: Data, finished: Bool) -> (Int, Data)? {
        guard let end = data.range(of: Data("\r\n\r\n".utf8)),
              let head = String(data: data[data.startIndex..<end.lowerBound], encoding: .utf8) else { return nil }
        let lines = head.components(separatedBy: "\r\n")
        let words = lines[0].split(separator: " ")
        guard words.count > 1, let status = Int(words[1]) else { return nil }
        let body = Data(data[end.upperBound...])
        let length = lines.dropFirst().compactMap { line -> Int? in
            let parts = line.split(separator: ":", maxSplits: 1)
            guard parts.count == 2, parts[0].lowercased() == "content-length" else { return nil }
            return Int(parts[1].trimmingCharacters(in: .whitespaces))
        }.first
        guard let length else { return finished ? (status, body) : nil }
        return body.count >= length ? (status, Data(body.prefix(length))) : nil
    }

    private static func send(_ data: Data, on connection: NWConnection) async throws {
        try await withCheckedThrowingContinuation { (done: CheckedContinuation<Void, Error>) in
            connection.send(content: data, completion: .contentProcessed { error in
                if let error { done.resume(throwing: error) } else { done.resume() }
            })
        }
    }

    private static func receive(on connection: NWConnection) async throws -> (Data, Bool) {
        try await withCheckedThrowingContinuation { done in
            connection.receive(minimumIncompleteLength: 1, maximumLength: 1 << 16) { data, _, finished, error in
                if let error, data == nil {
                    done.resume(throwing: error)
                } else {
                    done.resume(returning: (data ?? Data(), finished))
                }
            }
        }
    }
}
