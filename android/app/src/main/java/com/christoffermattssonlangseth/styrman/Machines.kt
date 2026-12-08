// The Macs this phone is paired with: one connection each, all of them live while the
// app is open (as on iOS). The list shows every Mac's sessions together, and each
// session talks to its own Mac.

package com.christoffermattssonlangseth.styrman

import android.content.Context
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue

class Machines private constructor(context: Context) {
    private val app = context.applicationContext
    private val store = CredentialStore(app)

    /** Paired Macs, in the order they were paired. */
    val all = mutableStateListOf<DaemonConnection>()
    /** The Mac new things go to by default (new sessions, usage): the last one chosen. */
    var current: DaemonConnection? by mutableStateOf(null)
        private set
    /** Who wants the connections open: the visible app, the background service. */
    private val holders = HashSet<String>()
    private var pushToken: String? = null

    init {
        store.loadAll().forEach { all += DaemonConnection(app, it) }
        current = all.firstOrNull { it.credentials?.deviceId == store.currentId() } ?: all.firstOrNull()
    }

    val paired get() = all.isNotEmpty()
    /** More than one Mac: sessions say which they're on. */
    val several get() = all.size > 1
    /** The visible app holds the connections. */
    val appVisible get() = DaemonConnection.APP in holders

    /** Every Mac's sessions, the most recently active first. */
    val sessions: List<SessionSummary>
        get() = all.flatMap { it.sessions.toList() }.distinctBy { it.id }.sortedByDescending { it.updatedMs }

    /** Sessions whose Mac is known before its list arrives (opened from a notification). */
    private val owners = HashMap<String, DaemonConnection>()

    /** The Mac a session is on. */
    fun connection(session: String): DaemonConnection? =
        all.firstOrNull { it.session(session) != null } ?: owners[session]?.takeIf { it in all } ?: current

    /** Open [session] (a notification was tapped): on the Mac named, else the one that has it. */
    fun open(session: String, deviceId: String?) {
        byDevice(deviceId)?.let { owners[session] = it }
        Nav.requestedSession = session
    }

    /** Its Mac's name, when there's more than one to tell apart. */
    fun machineName(session: String): String? =
        if (several) all.firstOrNull { it.session(session) != null }?.host?.takeIf { it.isNotEmpty() } else null

    fun byDevice(deviceId: String?): DaemonConnection? =
        deviceId?.takeIf { it.isNotEmpty() }?.let { id -> all.firstOrNull { it.credentials?.deviceId == id } }

    fun select(c: DaemonConnection) {
        if (c !in all) return
        current = c
        c.credentials?.deviceId?.let(store::setCurrent)
    }

    fun hold(who: String) {
        holders += who
        all.forEach { it.hold(who) }
    }

    fun release(who: String) {
        holders -= who
        all.forEach { it.release(who) }
    }

    fun refresh() = all.forEach { it.refresh() }

    fun updatePushToken(token: String?) {
        if (token.isNullOrBlank()) return
        pushToken = token
        all.forEach { it.updatePushToken(token) }
    }

    /** Just paired: the first Mac or one more. A Mac paired again replaces its old pairing. */
    fun pair(c: Credentials) {
        val existing = all.firstOrNull {
            val o = it.credentials ?: return@firstOrNull false
            (c.deviceId.isNotEmpty() && o.deviceId == c.deviceId) || o.wsUrl == c.wsUrl
        }
        val conn = existing ?: DaemonConnection(app, null).also { all += it }
        conn.adopt(c)
        holders.forEach(conn::hold)
        pushToken?.let(conn::updatePushToken)
        select(conn)
    }

    /** Forget a Mac. */
    fun forget(c: DaemonConnection) {
        holders.forEach(c::release)
        c.forget()
        all.remove(c)
        if (current === c) {
            current = all.firstOrNull()
            current?.credentials?.deviceId?.let(store::setCurrent)
        }
    }

    companion object {
        @Volatile private var instance: Machines? = null

        /** The one set of Macs, shared by the app, the background service and push. */
        fun shared(context: Context): Machines =
            instance ?: synchronized(this) { instance ?: Machines(context.applicationContext).also { instance = it } }

        fun sharedIfCreated(): Machines? = instance
    }
}
