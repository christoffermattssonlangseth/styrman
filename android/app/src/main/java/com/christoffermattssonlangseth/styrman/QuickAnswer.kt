// HTTP calls to styrd's notification endpoints (/v1/permission/..., /v1/brief/...),
// matching iOS's QuickAnswer in ios/Shared/Credentials.swift. Used when an FCM data
// message arrives or when the user taps Allow/Deny directly on a notification.

package com.christoffermattssonlangseth.styrman

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import okhttp3.HttpUrl.Companion.toHttpUrl
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import java.io.IOException
import java.util.concurrent.TimeUnit
import javax.net.ssl.SSLContext

object QuickAnswer {
    data class Option(val id: String, val kind: String, val label: String)

    data class Details(
        val open: Boolean,
        val agent: String,
        val repo: String,
        /** The command for shell tools, else the tool's one-line title. */
        val text: String,
        val options: List<Option>,
    ) {
        val allowOnce: Option? get() = options.firstOrNull { it.kind == "allow_once" }
        val allowAlways: Option? get() = options.firstOrNull { it.kind == "allow_always" }
        val primaryAllow: Option? get() = allowOnce ?: allowAlways
        val deny: Option?
            get() = options.firstOrNull { it.kind == "reject_once" }
                ?: options.firstOrNull { it.kind == "reject_always" }
    }

    data class Brief(
        val agent: String,
        val repo: String,
        val asked: String?,
        val line: String?,
        val status: String,
        val acceptsPrompts: Boolean?,
    )

    class Error(val status: Int, message: String) : Exception(message)

    private val http = OkHttpClient.Builder()
        .connectTimeout(5, TimeUnit.SECONDS)
        .callTimeout(8, TimeUnit.SECONDS)
        .build()

    private fun pinnedClient(lan: LanRoute): OkHttpClient {
        val tm = PinnedTrust(lan.cert)
        val ssl = SSLContext.getInstance("TLS").apply { init(null, arrayOf(tm), null) }
        val hosts = lan.urls.map { it.removePrefix("wss://").substringBefore('/').substringBeforeLast(':') }.toSet()
        return http.newBuilder()
            .connectTimeout(4, TimeUnit.SECONDS)
            .callTimeout(8, TimeUnit.SECONDS)
            .sslSocketFactory(ssl.socketFactory, tm)
            .hostnameVerifier { host, _ -> host in hosts }
            .build()
    }

    private fun routes(c: Credentials): List<Pair<String, OkHttpClient>> {
        val out = ArrayList<Pair<String, OkHttpClient>>()
        out += c.wsUrl to http
        c.lan?.let { lan ->
            val cl = pinnedClient(lan)
            lan.urls.forEach { u -> out += u to cl }
        }
        return out
    }

    private fun check(code: Int, body: String) {
        if (code == 200) return
        val message = runCatching {
            (json.parseToJsonElement(body) as? JsonObject)?.str("error")
        }.getOrNull() ?: "The Mac answered with an error ($code)."
        throw Error(code, message)
    }

    private suspend fun execute(
        c: Credentials,
        build: (baseUrl: String) -> Request,
    ): String = withContext(Dispatchers.IO) {
        var lastIo: IOException? = null
        for ((wsUrl, client) in routes(c)) {
            val req = build(httpBaseOf(wsUrl))
            try {
                client.newCall(req).execute().use { r ->
                    val text = r.body.string()
                    check(r.code, text)
                    return@withContext text
                }
            } catch (e: IOException) {
                lastIo = e
            }
        }
        throw Error(0, lastIo?.message ?: "Couldn't reach the Mac.")
    }

    suspend fun details(c: Credentials, session: String, request: String): Details {
        val text = execute(c) { base ->
            val url = base.toHttpUrl().newBuilder()
                .addPathSegments("v1/permission")
                .addPathSegment(session)
                .addPathSegment(request)
                .build()
            Request.Builder().url(url).header("Authorization", "Bearer ${c.token}").build()
        }
        return parseDetails(text) ?: throw Error(0, "Unexpected response from the Mac.")
    }

    suspend fun brief(c: Credentials, session: String): Brief {
        val text = execute(c) { base ->
            val url = base.toHttpUrl().newBuilder()
                .addPathSegments("v1/brief")
                .addPathSegment(session)
                .build()
            Request.Builder().url(url).header("Authorization", "Bearer ${c.token}").build()
        }
        return parseBrief(text) ?: throw Error(0, "Unexpected response from the Mac.")
    }

    suspend fun answer(c: Credentials, session: String, request: String, option: String) {
        val payload = buildJsonObject { put("option", option) }
            .toString()
            .toRequestBody("application/json".toMediaType())
        execute(c) { base ->
            val url = base.toHttpUrl().newBuilder()
                .addPathSegments("v1/permission")
                .addPathSegment(session)
                .addPathSegment(request)
                .build()
            Request.Builder()
                .url(url)
                .header("Authorization", "Bearer ${c.token}")
                .post(payload)
                .build()
        }
    }

    fun parseDetails(raw: String): Details? {
        val o = runCatching { json.parseToJsonElement(raw) as? JsonObject }.getOrNull() ?: return null
        val options = o.arr("options").orEmpty().mapNotNull { el ->
            val p = el as? JsonObject ?: return@mapNotNull null
            val id = p.str("id") ?: return@mapNotNull null
            Option(id, p.str("kind") ?: "other", p.str("label") ?: "")
        }
        return Details(
            open = o.bool("open") ?: false,
            agent = o.str("agent") ?: "Agent",
            repo = o.str("repo") ?: "",
            text = o.str("text") ?: "",
            options = options,
        )
    }

    fun parseBrief(raw: String): Brief? {
        val o = runCatching { json.parseToJsonElement(raw) as? JsonObject }.getOrNull() ?: return null
        return Brief(
            agent = o.str("agent") ?: "Agent",
            repo = o.str("repo") ?: "",
            asked = o.str("asked")?.takeIf { it.isNotBlank() },
            line = o.str("line")?.takeIf { it.isNotBlank() },
            status = o.str("status") ?: "",
            acceptsPrompts = o.bool("accepts_prompts"),
        )
    }
}
