package com.christoffermattssonlangseth.styrman

import android.content.Context
import android.os.Handler
import android.os.Looper
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.JsonObject
import okhttp3.HttpUrl.Companion.toHttpUrl
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import java.io.File
import java.io.IOException
import java.security.MessageDigest
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import java.util.concurrent.TimeUnit
import javax.net.ssl.SSLContext
import javax.net.ssl.X509TrustManager

/** The connection to styrd's phone API, and everything it knows (Compose state). */
/** One paired Mac: its connection and what it says. [Machines] holds one per Mac. */
class DaemonConnection(context: Context, initial: Credentials?, demo: Boolean = false) {
    sealed interface State {
        data object Unpaired : State
        data object Connecting : State
        data object Connected : State
        data class Offline(val why: String) : State
        data object Unauthorized : State
    }

    private val app = context.applicationContext
    private val store = CredentialStore(context)
    private val main = Handler(Looper.getMainLooper())
    private val http = OkHttpClient.Builder()
        .pingInterval(20, TimeUnit.SECONDS)
        .readTimeout(0, TimeUnit.MILLISECONDS)
        .build()

    /** The Demo Mac: offline sample content, no network or push. */
    val isDemo = demo
    private val demoMac = if (demo) DemoMac(
        deliver = { text -> main.post { handle(ServerMsg.parse(text)) } },
        later = { ms, f -> main.postDelayed(f, ms) },
    ) else null

    var credentials: Credentials? by mutableStateOf(initial)
        private set
    var state: State by mutableStateOf(if (credentials == null && !demo) State.Unpaired else State.Connecting)
        private set
    val sessions = mutableStateListOf<SessionSummary>()
    var host by mutableStateOf(credentials?.host ?: "")
        private set
    var usageSupported by mutableStateOf(false)
        private set
    var usage by mutableStateOf<List<UsageProvider>?>(null)
        private set
    var warnings by mutableStateOf(listOf<String>())
        private set
    /** Last error the daemon reported for something this phone asked (shown briefly). */
    var lastError: String? by mutableStateOf(null)
    /** A session to open (just started from the phone). */
    var requestedSession: String?
        get() = Nav.requestedSession
        set(v) { Nav.requestedSession = v }
    /** Opened from inside a session (a helper's chip or chat): goes on top, Back returns. */
    var pushedSession: String?
        get() = Nav.pushedSession
        set(v) { Nav.pushedSession = v }
    var folders: FolderListing? by mutableStateOf(null)
        private set
    /** True while connected over the local-network fallback (Tailscale unreachable). */
    var overLocalNetwork by mutableStateOf(false)
        private set

    /** A session folder's uncommitted changes, or why they couldn't be read. */
    data class Changes(val branch: String?, val files: List<FileDiff>, val truncated: Boolean, val error: String? = null)

    /** Uncommitted changes asked for, per session. */
    val changes = mutableStateMapOf<String, Changes>()
    /** Terminal screens being watched, per session. */
    val screens = mutableStateMapOf<String, ServerMsg.Screen>()
    // The daemon's errors name no session: one arriving while changes are awaited is theirs.
    private var awaitingChanges: String? = null

    private val timelines = HashMap<String, SessionTimeline>()
    private val watched = HashSet<String>()
    private var ws: WebSocket? = null
    private var generation = 0
    private var backoffMs = 1000L
    private var wanted = false
    private var startPrompt: String? = null
    /** The URL the socket was opened to, and the one it's connected over (Tailscale or
     *  the local network); HTTP calls take the same route. */
    private var connectingUrl: String? = null
    private var activeUrl: String? = null
    /** Who wants the connection open: the visible app, the background service. */
    private val holders = HashSet<String>()
    /** The app is on screen (then nothing is notified: the user sees it). */
    val appVisible get() = APP in holders
    private val alerts = Alerts()
    @Volatile private var pushToken: String? = PushTokens.cached(app)

    companion object {
        /** The [hold] name of the visible app. */
        const val APP = "app"

    }

    fun timeline(id: String) = timelines.getOrPut(id) { SessionTimeline(id) }
    fun session(id: String) = sessions.firstOrNull { it.id == id }

    // ---- lifecycle ----

    /** Keep the connection open for [who] ([APP] or the background service); it closes
     *  when no one holds it. */
    fun hold(who: String) {
        val first = holders.isEmpty()
        holders += who
        if (first && !wanted) start()
    }

    fun release(who: String) {
        if (!holders.remove(who)) return
        if (holders.isEmpty()) stop()
    }

    fun start() {
        wanted = true
        connect()
    }

    fun stop() {
        wanted = false
        generation++
        ws?.close(1000, null)
        ws = null
        timelines.values.forEach { it.isLive = false }
        if (credentials != null && state != State.Unauthorized) state = State.Offline("Disconnected")
    }

    fun adopt(c: Credentials) {
        usage = null
        usageSupported = false
        store.save(c, previous = credentials)
        credentials = c
        host = c.host
        backoffMs = 1000
        stop()
        start()
    }

    fun forget() {
        stop()
        usage = null
        usageSupported = false
        credentials?.let(store::remove)
        credentials = null
        sessions.clear()
        alerts.clear()
        timelines.clear()
        changes.clear()
        screens.clear()
        state = State.Unpaired
    }

    /** [lanIndex] < 0: the Tailscale URL; otherwise that local-network fallback URL. */
    private fun connect(lanIndex: Int = -1) {
        demoMac?.let { if (wanted) it.start(); return }
        val c = credentials ?: run { state = State.Unpaired; return }
        if (!wanted) return
        val gen = ++generation
        state = State.Connecting
        val lan = c.lan
        val (url, client) = if (lanIndex < 0 || lan == null) c.wsUrl to http
            else lan.urls[lanIndex] to pinnedClient(lan)
        overLocalNetwork = lanIndex >= 0
        connectingUrl = url
        val req = Request.Builder().url(url).header("Authorization", "Bearer ${c.token}").build()
        ws = client.newWebSocket(req, object : WebSocketListener() {
            override fun onMessage(webSocket: WebSocket, text: String) {
                val msg = runCatching { ServerMsg.parse(text) }.getOrNull() ?: return
                main.post { if (gen == generation) handle(msg) }
            }

            override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                main.post { if (gen == generation) lost(response?.code == 401, t.message ?: "connection lost", lanIndex) }
            }

            override fun onClosed(webSocket: WebSocket, code: Int, reason: String) {
                main.post { if (gen == generation) lost(false, "connection closed", lanIndex) }
            }
        })
    }

    private var pinned: Pair<LanRoute, OkHttpClient>? = null

    /** A client that trusts only the Mac's local-network certificate (pinned by SHA-256). */
    private fun pinnedClient(lan: LanRoute): OkHttpClient {
        pinned?.let { (r, cl) -> if (r == lan) return cl }
        val tm = PinnedTrust(lan.cert)
        val ssl = SSLContext.getInstance("TLS").apply { init(null, arrayOf(tm), null) }
        val hosts = lan.urls.map { it.removePrefix("wss://").substringBefore('/').substringBeforeLast(':') }.toSet()
        val cl = http.newBuilder()
            .connectTimeout(4, TimeUnit.SECONDS)
            .sslSocketFactory(ssl.socketFactory, tm)
            // The certificate is pinned; it names no address, so check the host is one we were given.
            .hostnameVerifier { host, _ -> host in hosts }
            .build()
        pinned = lan to cl
        return cl
    }

    private fun lost(unauthorized: Boolean, why: String, lanIndex: Int = -1) {
        val wasConnected = state == State.Connected
        overLocalNetwork = false
        activeUrl = null
        timelines.values.forEach { it.isLive = false }
        awaitingChanges?.let { changes[it] = Changes(null, emptyList(), false, error = "The connection to the Mac was lost.") }
        awaitingChanges = null
        if (unauthorized) {
            state = State.Unauthorized
            return
        }
        // Tailscale unreachable: try the Mac on the local network before waiting.
        val lan = credentials?.lan
        if (!wasConnected && wanted && lan != null && lanIndex + 1 < lan.urls.size) {
            connect(lanIndex + 1)
            return
        }
        state = State.Offline(if (wasConnected) "Connection lost" else "Can't reach ${host.ifEmpty { "the Mac" }}")
        if (!wanted) return
        val wait = backoffMs
        backoffMs = (backoffMs * 2).coerceAtMost(30_000)
        main.postDelayed({ if (wanted && state !is State.Connected) connect() }, wait)
    }

    /** Keep the Mac's local-network route (it changes with its Wi-Fi address). */
    private fun remember(lan: LanRoute?) {
        val c = credentials ?: return
        if (lan == null || (c.lanUrls == lan.urls && c.lanCert == lan.cert)) return
        val updated = c.copy(lanUrls = lan.urls, lanCert = lan.cert)
        store.save(updated, previous = c)
        credentials = updated
    }

    private fun send(o: JsonObject): Boolean {
        demoMac?.let { mac ->
            return mac.send(o).also { if (!it) lastError = "That isn't available in the demo. Pair your Mac to try it." }
        }
        return ws?.send(o.toString()) == true
    }

    // ---- messages ----

    private fun handle(msg: ServerMsg) {
        when (msg) {
            is ServerMsg.Hello -> {
                remember(msg.lan)
                host = msg.host
                warnings = msg.warnings
                usageSupported = msg.usageSupported
                state = State.Connected
                activeUrl = connectingUrl
                backoffMs = 1000
                registerPushIfReady()
                watched.forEach { subscribe(it) }
            }
            is ServerMsg.Usage -> usage = msg.providers
            is ServerMsg.Sessions -> {
                sessions.clear()
                sessions.addAll(msg.sessions.sortedByDescending { it.updatedMs })
                msg.sessions.forEach(::noticeStatus)
            }
            is ServerMsg.SessionUpdated -> {
                sessions.removeAll { it.id == msg.session.id }
                sessions.add(msg.session)
                sessions.sortByDescending { it.updatedMs }
                noticeStatus(msg.session)
            }
            is ServerMsg.SessionRemoved -> {
                sessions.removeAll { it.id == msg.id }
                alerts.forget(msg.id)
            }
            is ServerMsg.Events -> timelines[msg.session]?.apply(msg.events)
            is ServerMsg.Subscribed -> timelines[msg.session]?.isLive = true
            is ServerMsg.EventMsg -> timelines[msg.event.session]?.apply(listOf(msg.event))
            is ServerMsg.PromptQueued -> timelines[msg.session]?.markQueued(msg.text, msg.id)
            is ServerMsg.PromptDelivered -> timelines[msg.session]?.markDelivered(msg.text, msg.id)
            is ServerMsg.Folders -> folders = msg.listing
            is ServerMsg.SessionStarting -> {
                startPrompt?.let { timeline(msg.session).addPending(it) }
                startPrompt = null
                requestedSession = msg.session
                send(ClientMsg.listSessions())
            }
            is ServerMsg.Changes -> {
                if (awaitingChanges == msg.session) awaitingChanges = null
                changes[msg.session] = Changes(msg.branch, GitChanges.files(msg.diff), msg.truncated)
            }
            is ServerMsg.Screen -> screens[msg.session] = msg
            is ServerMsg.Preview -> timelines[msg.session]?.let {
                it.showPreview(msg.text)
                it.showStatus(msg.status)
            }
            is ServerMsg.Error -> {
                // A refused message says so on its own bubble, with Retry.
                val id = msg.id
                if (id?.startsWith("permission-") == true) {
                    lastError = msg.message
                    return
                }
                if (id != null && timelines.values.any { it.markFailed(id, msg.message) }) return
                val waiting = awaitingChanges
                if (waiting != null) {
                    awaitingChanges = null
                    changes[waiting] = Changes(null, emptyList(), false, error = msg.message)
                } else lastError = msg.message
            }
            is ServerMsg.Unknown -> {}
        }
    }

    /** Statuses are tracked always (so a change seen on screen isn't notified later);
     *  notified only from the background, with the setting on. */
    private fun noticeStatus(s: SessionSummary) {
        if (isDemo) return
        val alert = alerts.check(s) ?: return
        if (!appVisible && Notifier.enabled(app)) Notifier.post(app, alert, credentials?.deviceId)
    }

    // ---- files an agent showed ----

    /** A file can't be fetched; the message is for the user. */
    class FileError(message: String) : Exception(message)

    /** A file an agent showed (`styr show`), from the cache or the Mac. Shown files never
     *  change, so a copy kept once is good for good. Call on the main thread. */
    suspend fun sharedFile(session: String, file: String): ByteArray {
        val cached = sharedFileCache(session, file)
        withContext(Dispatchers.IO) { cached?.takeIf { it.isFile }?.readBytes() }?.let { return it }
        val c = credentials ?: throw FileError("Not paired with a Mac.")
        // Over the same route as the live connection (Tailscale or the pinned local network).
        val url = activeUrl ?: c.wsUrl
        val lan = c.lan
        val client = (if (lan != null && url in lan.urls) pinnedClient(lan) else http)
            .newBuilder().callTimeout(60, TimeUnit.SECONDS).build()
        val target = httpBaseOf(url).toHttpUrl().newBuilder()
            .addPathSegments("v1/file").addPathSegment(session).addPathSegment(file).build()
        val req = Request.Builder().url(target).header("Authorization", "Bearer ${c.token}").build()
        return withContext(Dispatchers.IO) {
            val body = try {
                client.newCall(req).execute().use { r ->
                    when {
                        r.code == 404 -> throw FileError("The Mac no longer has this file.")
                        r.code == 401 -> throw FileError("This phone isn't authorized on the Mac anymore.")
                        !r.isSuccessful -> throw FileError("Couldn't load it (${r.code}).")
                    }
                    r.body.bytes()
                }
            } catch (e: IOException) {
                throw FileError("Couldn't reach the Mac.")
            }
            if (cached != null) runCatching {
                cached.parentFile?.mkdirs()
                val tmp = File(cached.path + ".part")
                tmp.writeBytes(body)
                tmp.renameTo(cached)
            }
            body
        }
    }

    /** Where a shown file is kept (the cache dir: Android may clear it; it's fetched again). */
    private fun sharedFileCache(session: String, file: String): File? {
        val f = safeName(file)
        if (f.isEmpty()) return null
        return File(app.cacheDir, "shown/${safeName(session)}/$f")
    }

    // ---- actions ----

    fun watch(id: String) {
        watched += id
        if (state == State.Connected) subscribe(id)
    }

    fun unwatch(id: String) {
        watched -= id
        if (state == State.Connected) send(ClientMsg.unsubscribe(id))
    }

    private fun subscribe(id: String) = send(ClientMsg.subscribe(id, timeline(id).lastSeq))

    fun refreshUsage() {
        if (state == State.Connected && usageSupported) send(ClientMsg.getUsage())
    }

    fun refresh() {
        if (state == State.Connected) send(ClientMsg.listSessions()) else { backoffMs = 1000; connect() }
    }

    fun resolvePermission(session: String, request: String, option: String): Boolean {
        if (state != State.Connected) return false
        if (!send(ClientMsg.resolvePermission(session, request, option))) {
            lastError = "Your answer didn't reach the Mac. Try again, or answer in the terminal."
            return false
        }
        return true
    }

    fun sendPrompt(session: String, text: String): Boolean {
        val t = text.trim()
        if (state != State.Connected || t.isEmpty()) return false
        // The bubble's id goes with it: the Mac's answers name it.
        val id = java.util.UUID.randomUUID().toString()
        if (!send(ClientMsg.sendPrompt(session, t, id))) {
            lastError = "The connection closed before the message could be sent."
            return false
        }
        val timeline = timeline(session)
        timeline.addPending(t, id)
        main.postDelayed({ timeline.markUnconfirmed(id) }, 15_000)
        return true
    }

    /** Send a message that failed or went unconfirmed once more. */
    fun retryPrompt(session: String, id: String): Boolean {
        if (state != State.Connected) return false
        val p = timeline(session).pending.firstOrNull { it.id == id } ?: return false
        // The old bubble goes only once the new one is on its way: nothing is lost.
        if (!sendPrompt(session, p.text)) return false
        timeline(session).removePending(id)
        return true
    }

    /** Press keys in the agent's terminal, to answer what the app can't show as a card. */
    fun pressKeys(session: String, keys: List<String>) {
        if (state != State.Connected) return
        send(ClientMsg.pressKeys(session, keys))
        // The screen follows, a moment later.
        main.postDelayed({ watchScreen(session) }, 400)
    }

    /** Stop the agent's current turn (Esc in its terminal). */
    fun interrupt(session: String) {
        if (state == State.Connected) send(ClientMsg.interrupt(session))
    }

    /** Quit the agent on the Mac (closing the tab if the phone opened it) and drop it from the list. */
    fun endSession(session: String) {
        if (state != State.Connected) return
        sessions.removeAll { it.id == session }
        send(ClientMsg.endSession(session))
    }

    /** Name a session (blank: its own name again); its cmux tab on the Mac takes it too. */
    fun rename(session: String, name: String) {
        if (state != State.Connected) return
        val clean = name.trim().split(Regex("\\s+")).filter { it.isNotEmpty() }.joinToString(" ")
        val i = sessions.indexOfFirst { it.id == session }
        if (i >= 0) sessions[i] = sessions[i].copy(name = clean.ifEmpty { null })
        send(ClientMsg.rename(session, clean))
    }

    /** Switch the permission mode. The Mac presses Shift+Tab until the footer shows it; if
     *  the session's mode hasn't followed after a few seconds, say so. */
    fun setMode(session: String, mode: PermissionMode) {
        if (state != State.Connected) return
        send(ClientMsg.setMode(session, mode.wire))
        main.postDelayed({
            val s = this.session(session) ?: return@postDelayed
            if (s.mode != mode.wire && lastError == null) {
                lastError = "${s.agent.displayName} didn't switch to ${mode.label}. " +
                    "This version may not have that mode, or a dialog is open in its terminal."
            }
        }, 6_000)
    }

    /** Ask for the session folder's uncommitted changes (they arrive in `changes`). */
    fun getChanges(session: String) {
        if (state != State.Connected) {
            changes[session] = Changes(null, emptyList(), false, error = "Not connected to the Mac.")
            return
        }
        changes.remove(session)
        awaitingChanges = session
        send(ClientMsg.getChanges(session))
    }

    /** Ask for the terminal screen for the next 20 s (call again to keep it). */
    fun watchScreen(session: String) {
        if (state == State.Connected) send(ClientMsg.watchScreen(session))
    }

    fun stopSharing(session: String) {
        if (state != State.Connected) return
        sessions.removeAll { it.id == session }
        send(ClientMsg.stopSharing(session))
    }

    fun createFolder(parent: String, name: String) {
        if (state == State.Connected) send(ClientMsg.createFolder(parent, name))
    }

    fun listFolders(path: String? = null) {
        if (state == State.Connected) send(ClientMsg.listFolders(path))
    }

    fun updatePushToken(token: String?) {
        if (token.isNullOrBlank()) return
        pushToken = token
        main.post { registerPushIfReady() }
    }

    private fun registerPushIfReady() {
        if (isDemo) return
        val token = pushToken?.takeIf { it.isNotBlank() } ?: return
        if (state == State.Connected) {
            send(ClientMsg.registerPush(token, platform = "fcm", env = "production"))
        }
    }

    fun startSession(agent: AgentKind, cwd: String, prompt: String?): Boolean {
        if (state != State.Connected) return false
        startPrompt = prompt?.trim()?.takeIf { it.isNotEmpty() }
        send(ClientMsg.startSession(agent, cwd, startPrompt))
        return true
    }
}

private fun safeName(s: String) = s.filter { it.isLetterOrDigit() || it in "._-" }.trimStart('.')

/** Trusts exactly one certificate: the one whose SHA-256 (DER, lowercase hex) is [pin]. */
class PinnedTrust(private val pin: String) : X509TrustManager {
    override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?) {
        val leaf = chain?.firstOrNull() ?: throw CertificateException("no certificate")
        if (fingerprint(leaf.encoded) != pin) throw CertificateException("not the Mac's certificate")
    }

    override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?) =
        throw CertificateException("not a server")

    override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()

    companion object {
        fun fingerprint(der: ByteArray): String =
            MessageDigest.getInstance("SHA-256").digest(der).joinToString("") { "%02x".format(it) }
    }
}

/** Where the app goes next, whichever Mac asked: shared by every connection. */
object Nav {
    /** A session to open (just started from the phone, or from a notification). */
    var requestedSession: String? by mutableStateOf(null)
    /** Opened from inside a session (a helper's chip or chat): goes on top, Back returns. */
    var pushedSession: String? by mutableStateOf(null)
}
