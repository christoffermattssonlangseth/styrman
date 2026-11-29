package com.christoffermattssonlangseth.styrman

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** `file_shared` (from `styr show`), as the Mac sends it. */
class SharedFileTest {
    private fun event(kind: String) = ServerMsg.parse(
        """{"type":"event","event":{"session":"S","seq":7,"at_ms":5,"source":"hook","kind":$kind}}""",
    ) as ServerMsg.EventMsg

    @Test fun decodesAndJoinsTheTimeline() {
        val ev = event("""{"type":"file_shared","file":"a1b2.png","name":"umap.png","mime":"image/png","bytes":2048,"caption":"UMAP of the cells"}""")
        val f = (ev.event.kind as EventKind.FileShared).file
        assertEquals(SharedFile("a1b2.png", "umap.png", "image/png", 2048, "UMAP of the cells"), f)
        assertTrue(f.isImage)

        val t = SessionTimeline("S")
        t.apply(listOf(ev.event))
        assertEquals(TimelineItem.File("7", f), t.items.single())
    }

    @Test fun svgAndPdfAreCards() {
        val svg = (event("""{"type":"file_shared","file":"x.svg","name":"plot.svg","mime":"image/svg+xml","bytes":10}""").event.kind as EventKind.FileShared).file
        assertFalse(svg.isImage)
        assertNull(svg.caption)
        val pdf = (event("""{"type":"file_shared","file":"x.pdf","name":"r.pdf","mime":"application/pdf","bytes":10,"caption":" "}""").event.kind as EventKind.FileShared).file
        assertFalse(pdf.isImage)
        assertNull(pdf.caption)
    }

    @Test fun withoutAFileItIsUnknown() {
        assertTrue(event("""{"type":"file_shared","name":"umap.png"}""").event.kind is EventKind.Unknown)
    }
}
