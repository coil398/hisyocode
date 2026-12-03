package app.hisyocode.phone

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

class ContractTest {
    @Test
    fun parsesPairingLink() {
        val link = PairingLink.parse("http://192.168.1.2:8480/#k=abcdefghijklmnop1234")
        assertEquals("http://192.168.1.2:8480", link.endpoint)
        assertEquals("abcdefghijklmnop1234", link.code)
    }

    @Test
    fun rejectsLinkWithoutCode() {
        try {
            PairingLink.parse("http://192.168.1.2:8480/")
            fail()
        } catch (error: RemoteException) {
            assertTrue(error.message!!.contains("共有 URL"))
        }
    }

    @Test
    fun parsesProjectList() {
        val body = JSONArray(
            """[{"id":"native:/a","name":"a","cwd":"/a","location":{"type":"native"},"unreadCount":1,"threads":[
            {"key":"k","threadId":null,"title":"t","provider":"codex","cwd":"/a","location":{"type":"native"},
            "status":"waitingApproval","unread":true,"approvalCount":1}]}]""",
        )
        val thread = Project.list(body).single().threads.single()
        assertEquals("waitingApproval", thread.status)
        assertTrue(thread.notifiable)
        assertEquals("k", thread.target().getString("key"))
    }
}
