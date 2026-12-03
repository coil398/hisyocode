package app.hisyocode.phone

import java.io.IOException
import java.net.URI
import java.net.URLEncoder
import java.util.UUID
import java.util.concurrent.TimeUnit
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import org.json.JSONException
import org.json.JSONObject

/** PC の接続サーバーとの通信で起きる失敗。画面にはそのまま出せる文にする。 */
class RemoteException(message: String, val revoked: Boolean = false) : Exception(message)

class PairingLink(val endpoint: String, val code: String) {
    companion object {
        private val codePattern = Regex("[0-9A-Za-z_-]{16,256}")

        fun parse(text: String): PairingLink {
            val uri = try {
                URI(text.trim())
            } catch (_: Exception) {
                throw RemoteException("共有 URL を確認してください")
            }
            val scheme = uri.scheme?.lowercase()
            val fragment = uri.rawFragment.orEmpty()
            val code = fragment.removePrefix("k=")
            if (scheme !in listOf("http", "https") || uri.host.isNullOrEmpty() || uri.userInfo != null ||
                uri.rawQuery != null || !(uri.rawPath.isNullOrEmpty() || uri.rawPath == "/") ||
                !fragment.startsWith("k=") || !codePattern.matches(code)
            ) {
                throw RemoteException("共有 URL を確認してください")
            }
            val port = if (uri.port >= 0) ":${uri.port}" else ""
            return PairingLink("$scheme://${uri.host}$port", code)
        }
    }
}

class PairedDevice(val deviceId: String, val computerName: String, val token: String)

private val client = OkHttpClient.Builder()
    .connectTimeout(12, TimeUnit.SECONDS)
    .readTimeout(20, TimeUnit.SECONDS)
    .followRedirects(false)
    .build()

private val json = "application/json".toMediaType()

object Remote {
    fun pair(link: PairingLink, deviceName: String): PairedDevice {
        val name = URLEncoder.encode(deviceName.take(64), "UTF-8").replace("+", "%20")
        val request = Request.Builder()
            .url("${link.endpoint}/pair")
            .header("X-Hisyocode-Token-Scope", "phone")
            .header("X-Hisyocode-Pairing-Code", link.code)
            .header("X-Hisyocode-Device-Name", name)
            .build()
        val (status, body) = execute(request)
        return when (status) {
            200 -> try {
                val fields = JSONObject(body)
                PairedDevice(fields.getString("deviceId"), fields.optString("computerName"), fields.getString("token"))
            } catch (_: JSONException) {
                throw RemoteException("PC の応答を読めません")
            }
            401 -> throw RemoteException("接続できませんでした。PC で新しい QR を出してください")
            429 -> throw RemoteException("接続できませんでした。少し待ってから再試行してください")
            else -> throw RemoteException("PC の応答を読めません")
        }
    }

    fun call(computer: Computer, method: String, fields: JSONObject = JSONObject()): Any? {
        val id = UUID.randomUUID().toString()
        val payload = JSONObject().put("id", id).put("method", method).put("body", fields)
        val request = Request.Builder()
            .url("${computer.endpoint}/phone")
            .header("Authorization", "Bearer ${computer.token}")
            .post(payload.toString().toRequestBody(json))
            .build()
        val (status, body) = execute(request)
        if (status == 401) throw RemoteException("接続が解除されました", revoked = true)
        if (status != 200) throw RemoteException("PC の応答を読めません")
        val reply = try {
            JSONObject(body)
        } catch (_: JSONException) {
            throw RemoteException("PC の応答を読めません")
        }
        if (reply.optString("id") != id) throw RemoteException("PC の応答を読めません")
        if (!reply.isNull("error") && reply.has("error")) {
            when (val message = reply.getString("error")) {
                "unauthorized" -> throw RemoteException("接続が解除されました", revoked = true)
                "invalid request" -> throw RemoteException("操作を確認してください")
                "unknown method" -> throw RemoteException("PC の hisyocode を更新してください")
                else -> throw RemoteException(message)
            }
        }
        return reply.opt("body")
    }

    private fun execute(request: Request): Pair<Int, String> = try {
        client.newCall(request).execute().use { it.code to it.body?.string().orEmpty() }
    } catch (_: IOException) {
        throw RemoteException("PC に接続できません")
    }
}
