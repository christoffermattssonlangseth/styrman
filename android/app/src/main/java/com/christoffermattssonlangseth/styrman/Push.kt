// Firebase Cloud Messaging client for Styrman push notifications.
//
// Shared contract with styrd:
// - Phone -> Mac: RegisterPush { token, env: "production", platform: "fcm" }
// - Mac -> Phone: data-only FCM message with string fields:
//   title, body, category (PERMISSION, QUESTION, TURN, TURN_FAILED, SHARED, ADMIN, DECK...),
//   session, request (optional), machine (optional).

package com.christoffermattssonlangseth.styrman

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import com.google.firebase.FirebaseApp
import com.google.firebase.messaging.FirebaseMessaging
import com.google.firebase.messaging.FirebaseMessagingService
import com.google.firebase.messaging.RemoteMessage
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeoutOrNull

/** Parsed fields of a data-only FCM message from styrd. */
data class PushPayload(
    val title: String,
    val body: String,
    val category: String,
    val session: String?,
    val request: String?,
    val machine: String?,
) {
    val channelId: String
        get() = when {
            category == "PERMISSION" || category == "PERMISSION_ACT" || category == "PERMISSION_ACT_ALWAYS" ->
                Notifier.CHANNEL_APPROVALS
            category == "QUESTION" -> Notifier.CHANNEL_QUESTIONS
            category == "TURN" || category == "TURN_FAILED" || category == "TURN_REPLY" ||
                category.startsWith("TURN_STEPS_") -> Notifier.CHANNEL_FINISHED
            else -> Notifier.CHANNEL_OTHER
        }

    val isApproval: Boolean
        get() = category == "PERMISSION" || category == "PERMISSION_ACT" || category == "PERMISSION_ACT_ALWAYS"

    val isTurn: Boolean
        get() = category == "TURN" || category == "TURN_FAILED" || category == "TURN_REPLY" ||
            category.startsWith("TURN_STEPS_")

    companion object {
        fun from(data: Map<String, String>): PushPayload = PushPayload(
            title = data["title"].orEmpty(),
            body = data["body"].orEmpty(),
            category = data["category"].orEmpty(),
            session = data["session"]?.takeIf { it.isNotBlank() },
            request = data["request"]?.takeIf { it.isNotBlank() },
            machine = data["machine"]?.takeIf { it.isNotBlank() },
        )
    }
}

/** One quick-answer button on an approval notification. */
data class PushAction(
    val label: String,
    val optionId: String,
    val isReject: Boolean,
)

/** Ready-to-post notification built from an FCM payload + optional Mac HTTP enrichment. */
data class PushNotificationSpec(
    val title: String,
    val body: String,
    val channelId: String,
    val session: String?,
    val machine: String?,
    val request: String?,
    val tag: String,
    val actions: List<PushAction>,
)

object PushNotificationBuilder {
    fun build(
        payload: PushPayload,
        details: QuickAnswer.Details? = null,
        brief: QuickAnswer.Brief? = null,
        resolvedMachine: String? = null,
    ): PushNotificationSpec {
        var title = payload.title.ifBlank { "Styrman" }
        var body = payload.body
        val actions = ArrayList<PushAction>()

        if (brief != null && brief.repo.isNotBlank()) {
            title = "${brief.agent} · ${brief.repo}"
        }

        if (payload.isApproval && details != null && details.open) {
            if (details.repo.isNotBlank()) {
                title = "${details.agent} · ${details.repo}"
            }
            val text = if (details.text.length > 400) details.text.take(399) + "…" else details.text
            val asked = brief?.asked
            body = when {
                !asked.isNullOrBlank() && text.isNotBlank() -> "“$asked”\nNeeds approval: $text"
                text.isNotBlank() -> "Needs your approval\n$text"
                else -> body.ifBlank { "Needs your approval" }
            }
            // Allow once when the agent offers it; otherwise (e.g. agy's "Do you trust this
            // folder?") its only Allow, on a button that says it's for always. Both or neither.
            val allow = details.allowOnce ?: details.allowAlways
            val deny = details.deny
            if (allow != null && deny != null) {
                actions += PushAction(if (details.allowOnce != null) "Allow once" else "Allow always", allow.id, isReject = false)
                actions += PushAction("Deny", deny.id, isReject = true)
            }
        } else if (payload.category == "TURN" && brief?.status == "waiting" && !brief.line.isNullOrBlank()) {
            body = brief.line
        }

        val tag = payload.session ?: payload.request ?: "push"
        return PushNotificationSpec(
            title = title,
            body = body,
            channelId = payload.channelId,
            session = payload.session,
            machine = resolvedMachine ?: payload.machine,
            request = payload.request,
            tag = tag,
            actions = actions,
        )
    }
}

/** Manages the FCM registration token; safely no-ops when google-services.json is absent. */
object PushTokens {
    private const val PREFS = "push"
    private const val KEY_TOKEN = "fcm_token"

    @Volatile private var listener: ((String) -> Unit)? = null

    fun setListener(onToken: (String) -> Unit) {
        listener = onToken
    }

    fun isConfigured(context: Context): Boolean =
        runCatching { FirebaseApp.getApps(context).isNotEmpty() }.getOrDefault(false)

    fun cached(context: Context): String? =
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getString(KEY_TOKEN, null)

    fun save(context: Context, token: String) {
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .edit().putString(KEY_TOKEN, token).apply()
    }

    fun onNewToken(context: Context, token: String) {
        if (token.isBlank()) return
        save(context, token)
        listener?.invoke(token)
        Machines.sharedIfCreated()?.updatePushToken(token)
    }

    fun refresh(context: Context, onToken: (String) -> Unit) {
        cached(context)?.let(onToken)
        if (!isConfigured(context)) return
        runCatching {
            FirebaseMessaging.getInstance().token.addOnSuccessListener { token ->
                if (!token.isNullOrBlank()) {
                    save(context, token)
                    onToken(token)
                }
            }
        }
    }
}

/** Receives data-only FCM messages from styrd, enriches PERMISSION via HTTP, and posts notifications. */
class StyrmanMessagingService : FirebaseMessagingService() {
    override fun onNewToken(token: String) {
        PushTokens.onNewToken(applicationContext, token)
    }

    override fun onMessageReceived(message: RemoteMessage) {
        val payload = PushPayload.from(message.data)
        if (payload.title.isBlank() && payload.body.isBlank() && payload.session == null) return
        if (!Notifier.allowed(applicationContext)) return

        // Called on a worker thread; the service may stop once this returns, so finish here.
        runBlocking {
            val session = payload.session
            val request = payload.request
            val creds = resolveCredentials(applicationContext, session, payload.machine)
            var details: QuickAnswer.Details? = null
            var brief: QuickAnswer.Brief? = null

            if (creds != null && session != null) {
                if (payload.isApproval && request != null) {
                    details = withTimeoutOrNull(7_000) {
                        runCatching { QuickAnswer.details(creds, session, request) }.getOrNull()
                    }
                    brief = withTimeoutOrNull(3_000) {
                        runCatching { QuickAnswer.brief(creds, session) }.getOrNull()
                    }
                } else if (payload.isTurn) {
                    brief = withTimeoutOrNull(5_000) {
                        runCatching { QuickAnswer.brief(creds, session) }.getOrNull()
                    }
                }
            }

            val spec = PushNotificationBuilder.build(
                payload = payload,
                details = details,
                brief = brief,
                resolvedMachine = creds?.deviceId ?: payload.machine,
            )
            Notifier.postPush(applicationContext, spec)
        }
    }
}

/** Answers a PERMISSION notification's Allow / Deny action over HTTP without opening the app. */
class PermissionActionReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val session = intent.getStringExtra(Notifier.EXTRA_SESSION) ?: return
        val request = intent.getStringExtra(Notifier.EXTRA_REQUEST) ?: return
        val option = intent.getStringExtra(Notifier.EXTRA_OPTION) ?: return
        val machine = intent.getStringExtra(Notifier.EXTRA_MACHINE)
        val title = intent.getStringExtra(Notifier.EXTRA_TITLE) ?: "Styrman"
        val tag = intent.getStringExtra(Notifier.EXTRA_TAG) ?: session
        val pending = goAsync()
        val app = context.applicationContext

        CoroutineScope(SupervisorJob() + Dispatchers.IO).launch {
            try {
                val creds = resolveCredentials(app, session, machine)
                    ?: throw QuickAnswer.Error(0, "Not paired with this Mac.")
                // A broadcast gets about ten seconds.
                withTimeoutOrNull(9_000) { QuickAnswer.answer(creds, session, request, option) }
                    ?: throw QuickAnswer.Error(0, "The Mac didn't answer in time.")
                Notifier.cancel(app, tag)
            } catch (e: Exception) {
                Notifier.cancel(app, tag)
                val why = e.message?.takeIf { it.isNotBlank() } ?: "Couldn't reach the Mac."
                Notifier.postAnswerFailed(
                    context = app,
                    title = title,
                    body = "Couldn't answer from here: $why Tap to open the session.",
                    session = session,
                    machine = machine,
                    request = request,
                )
            } finally {
                pending.finish()
            }
        }
    }
}

/** The paired Mac a push is about: the one named (styrd sends its host name; a
 *  notification's own extras carry the device id), else the one that has [session]. */
internal suspend fun resolveCredentials(context: Context, session: String?, machine: String?): Credentials? {
    val all = CredentialStore(context).loadAll()
    if (all.size <= 1) return all.firstOrNull()
    namedMachine(all, machine)?.let { return it }
    if (session == null) return null
    Machines.sharedIfCreated()?.all?.firstOrNull { it.session(session) != null }?.credentials?.let { c ->
        all.firstOrNull { it.deviceId == c.deviceId }?.let { return it }
    }
    // Ask each Mac whether it has the session.
    return all.firstOrNull { c -> withTimeoutOrNull(4_000) { runCatching { QuickAnswer.brief(c, session) }.isSuccess } == true }
}

/** The Mac [machine] names: by device id, or by the host name styrd puts in a push. */
internal fun namedMachine(all: List<Credentials>, machine: String?): Credentials? =
    machine?.takeIf { it.isNotBlank() }?.let { m -> all.firstOrNull { it.deviceId == m || it.host.equals(m, ignoreCase = true) } }
