package com.christoffermattssonlangseth.styrman

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class AlertsTest {
    private fun session(status: SessionStatus, helperOf: String? = null, activity: String? = null, shared: Boolean = true) =
        SessionSummary(
            id = "S", agent = AgentKind.Claude, nativeId = "n", cwd = "/Users/me/work/styrman", title = null, model = null,
            shared = shared, status = status, createdMs = 0, updatedMs = 0, lastSeq = 0, inTerminalWrapper = true,
            acceptsPrompts = true, helperOf = helperOf, activity = activity,
        )

    @Test fun approvalAndFinishedTurnsNotifyOnce() {
        val a = Alerts()
        assertNull(a.check(session(SessionStatus.Working))) // first sight: nothing
        assertEquals(
            Alert("S", "Claude · styrman needs your approval", "Run npm test?", approval = true),
            a.check(session(SessionStatus.NeedsApproval, activity = "Run npm test?")),
        )
        assertNull(a.check(session(SessionStatus.NeedsApproval, activity = "Run npm test?"))) // same again
        assertNull(a.check(session(SessionStatus.Working)))
        assertEquals("Claude · styrman is done", a.check(session(SessionStatus.Waiting))?.title)
        assertNull(a.check(session(SessionStatus.Waiting)))
    }

    @Test fun nothingForRestingHelpersOrOtherChanges() {
        assertNull(Alerts.alertFor(SessionStatus.Working, session(SessionStatus.Waiting, helperOf = "P")))
        // A helper asking for approval does need the user.
        assertEquals("Claude · styrman needs your approval",
            Alerts.alertFor(SessionStatus.Working, session(SessionStatus.NeedsApproval, helperOf = "P"))?.title)
        // Approval answered: back to waiting, not "done".
        assertNull(Alerts.alertFor(SessionStatus.NeedsApproval, session(SessionStatus.Waiting)))
        assertNull(Alerts.alertFor(SessionStatus.Working, session(SessionStatus.Done)))
        assertNull(Alerts.alertFor(SessionStatus.Working, session(SessionStatus.NeedsApproval, shared = false)))
    }

    @Test fun aNameReplacesTheRepo() {
        val s = session(SessionStatus.NeedsApproval).copy(name = "Bugfix")
        assertEquals("Claude · Bugfix needs your approval", Alerts.alertFor(SessionStatus.Working, s)?.title)
    }
}
