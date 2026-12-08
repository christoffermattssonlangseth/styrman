package com.christoffermattssonlangseth.styrman

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class UpdatesTest {
    private val releases = """[
      {"tag_name":"v0.9.0","draft":false,"prerelease":false,"html_url":"h0",
       "assets":[{"name":"styr.tar.gz","browser_download_url":"x"}]},
      {"tag_name":"android-v1.10.0","draft":false,"prerelease":true,"html_url":"h1",
       "assets":[{"name":"styrman-1.10.0.apk","browser_download_url":"pre"}]},
      {"tag_name":"android-v1.9.2","draft":false,"prerelease":false,"html_url":"h2",
       "assets":[{"name":"styrman-1.9.2.apk","browser_download_url":"https://example/1.9.2.apk"}]},
      {"tag_name":"android-v1.9.0","draft":false,"prerelease":false,"html_url":"h3",
       "assets":[{"name":"styrman-1.9.0.apk","browser_download_url":"old"}]}
    ]"""

    @Test
    fun newestPublishedAndroidReleaseWins() {
        assertEquals(Update("1.9.2", "https://example/1.9.2.apk", "h2"), Updates.newest(releases, "1.9.0"))
    }

    @Test
    fun nothingWhenCurrentOrNewer() {
        assertNull(Updates.newest(releases, "1.9.2"))
        assertNull(Updates.newest(releases, "2.0.0"))
        assertNull(Updates.newest("not json", "1.0.0"))
    }

    @Test
    fun versionsCompareByNumber() {
        assertTrue(Updates.compareVersions("1.10.0", "1.9.9") > 0)
        assertEquals(0, Updates.compareVersions("1.2", "1.2.0"))
        assertTrue(Updates.compareVersions("0.1.0-dev", "0.1.1") < 0)
    }
}
