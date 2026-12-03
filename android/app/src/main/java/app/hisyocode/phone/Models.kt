package app.hisyocode.phone

import org.json.JSONArray
import org.json.JSONObject

private fun JSONArray.objects(): List<JSONObject> = List(length()) { getJSONObject(it) }
private fun JSONObject.text(key: String): String? = if (isNull(key)) null else getString(key)

data class Location(val type: String, val distro: String?) {
    fun toJson(): JSONObject = JSONObject().put("type", type).apply { if (distro != null) put("distro", distro) }

    companion object {
        fun from(json: JSONObject) = Location(json.getString("type"), json.text("distro"))
    }
}

data class ThreadSummary(
    val key: String,
    val threadId: String?,
    val title: String,
    val provider: String,
    val cwd: String?,
    val location: Location,
    val status: String,
    val unread: Boolean,
    val approvalCount: Int,
) {
    val busy get() = status == "running" || status == "waitingApproval"
    val notifiable get() = status == "waitingApproval" || status == "completed" || status == "failed"

    fun target(): JSONObject = JSONObject().put("key", key).apply { if (threadId != null) put("threadId", threadId) }

    companion object {
        fun from(json: JSONObject) = ThreadSummary(
            key = json.getString("key"),
            threadId = json.text("threadId"),
            title = json.getString("title"),
            provider = json.getString("provider"),
            cwd = json.text("cwd"),
            location = Location.from(json.getJSONObject("location")),
            status = json.getString("status"),
            unread = json.getBoolean("unread"),
            approvalCount = json.getInt("approvalCount"),
        )
    }
}

data class Project(val id: String, val name: String, val cwd: String?, val location: Location, val threads: List<ThreadSummary>) {
    companion object {
        fun list(body: Any?): List<Project> = (body as JSONArray).objects().map { json ->
            Project(
                id = json.getString("id"),
                name = json.getString("name"),
                cwd = json.text("cwd"),
                location = Location.from(json.getJSONObject("location")),
                threads = json.getJSONArray("threads").objects().map(ThreadSummary::from),
            )
        }
    }
}

data class Item(val kind: String, val text: String, val detail: String?) {
    val isWork get() = kind == "work" || kind == "command" || kind == "file"
}

data class Turn(val index: Long, val items: List<Item>)

data class Approval(val id: String, val kind: String, val detail: String, val buttons: Boolean)

data class QueueItem(val id: String, val text: String, val images: Int, val error: String?)

data class Detail(
    val thread: ThreadSummary,
    val turns: List<Turn>,
    val approvals: List<Approval>,
    val queue: List<QueueItem>,
    val canSend: Boolean,
    val canInterrupt: Boolean,
    val canSendNow: Boolean,
) {
    companion object {
        fun from(json: JSONObject) = Detail(
            thread = ThreadSummary.from(json.getJSONObject("thread")),
            turns = json.getJSONArray("turns").objects().map { turn ->
                Turn(
                    turn.getLong("index"),
                    turn.getJSONArray("items").objects().map { Item(it.getString("kind"), it.getString("text"), it.text("detail")) },
                )
            },
            approvals = json.getJSONArray("approvals").objects().map {
                Approval(it.getString("id"), it.getString("kind"), it.getString("detail"), it.getBoolean("buttons"))
            },
            queue = json.getJSONArray("queue").objects().map {
                QueueItem(it.getString("id"), it.getString("text"), it.getInt("images"), it.text("error"))
            },
            canSend = json.getBoolean("canSend"),
            canInterrupt = json.getBoolean("canInterrupt"),
            canSendNow = json.getBoolean("canSendNow"),
        )
    }
}
