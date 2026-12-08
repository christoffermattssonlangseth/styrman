// Styrman for Android is released by link, not through Google Play: each release is a
// GitHub release tagged android-v<version> with the signed APK attached. The app checks
// for a newer one and offers to download it (Android then asks to install it).

package com.christoffermattssonlangseth.styrman

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import okhttp3.OkHttpClient
import okhttp3.Request
import java.util.concurrent.TimeUnit

/** A newer release: its version and where its APK downloads from. */
data class Update(val version: String, val apkUrl: String, val pageUrl: String)

object Updates {
    private const val RELEASES = "https://api.github.com/repos/christoffermattssonlangseth/styrman/releases?per_page=30"
    private const val TAG_PREFIX = "android-v"
    private val http = OkHttpClient.Builder().callTimeout(15, TimeUnit.SECONDS).build()

    /** Found by the last check; null when this is the latest (or it couldn't tell). */
    var available: Update? by mutableStateOf(null)
        private set
    private var checkedAtMs = 0L

    /** Check at most every few hours; release builds only (a dev build has no release). */
    suspend fun check(force: Boolean = false) {
        if (BuildConfig.DEBUG) return
        val now = System.currentTimeMillis()
        if (!force && now - checkedAtMs < 6 * 3_600_000L) return
        checkedAtMs = now
        val body = withContext(Dispatchers.IO) {
            runCatching {
                http.newCall(
                    Request.Builder().url(RELEASES).header("Accept", "application/vnd.github+json").build(),
                ).execute().use { r -> if (r.isSuccessful) r.body.string() else null }
            }.getOrNull()
        } ?: return
        available = newest(body, BuildConfig.VERSION_NAME)
    }

    /** The newest published android-v* release in GitHub's release list, if newer than [current]. */
    fun newest(releasesJson: String, current: String): Update? {
        val list = runCatching { json.parseToJsonElement(releasesJson) as? JsonArray }.getOrNull() ?: return null
        return list.mapNotNull { el ->
            val r = el as? JsonObject ?: return@mapNotNull null
            val tag = r.str("tag_name") ?: return@mapNotNull null
            if (!tag.startsWith(TAG_PREFIX) || r.bool("draft") == true || r.bool("prerelease") == true) return@mapNotNull null
            val apk = r.arr("assets").orEmpty().mapNotNull { it as? JsonObject }
                .firstOrNull { it.str("name")?.endsWith(".apk") == true }?.str("browser_download_url")
                ?: return@mapNotNull null
            Update(tag.removePrefix(TAG_PREFIX), apk, r.str("html_url") ?: apk)
        }.maxWithOrNull { a, b -> compareVersions(a.version, b.version) }
            ?.takeIf { compareVersions(it.version, current) > 0 }
    }

    /** Compares dotted versions number by number ("1.10.0" > "1.9.2"); a suffix is ignored. */
    fun compareVersions(a: String, b: String): Int {
        fun parts(v: String) = v.substringBefore('-').split('.').map { it.toIntOrNull() ?: 0 }
        val x = parts(a)
        val y = parts(b)
        for (i in 0 until maxOf(x.size, y.size)) {
            val c = (x.getOrElse(i) { 0 }).compareTo(y.getOrElse(i) { 0 })
            if (c != 0) return c
        }
        return 0
    }
}
