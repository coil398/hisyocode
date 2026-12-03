package app.hisyocode.phone

import android.content.Context
import android.content.SharedPreferences
import androidx.security.crypto.EncryptedSharedPreferences
import androidx.security.crypto.MasterKey
import org.json.JSONArray
import org.json.JSONObject

data class Computer(val id: String, val name: String, val endpoint: String, val token: String)

/** つないだ PC と端末キー。端末キーは Android Keystore の鍵で暗号化して保存する。 */
class Store(context: Context) {
    private val preferences: SharedPreferences = EncryptedSharedPreferences.create(
        context,
        "hisyocode",
        MasterKey.Builder(context).setKeyScheme(MasterKey.KeyScheme.AES256_GCM).build(),
        EncryptedSharedPreferences.PrefKeyEncryptionScheme.AES256_SIV,
        EncryptedSharedPreferences.PrefValueEncryptionScheme.AES256_GCM,
    )

    fun computers(): List<Computer> {
        val saved = preferences.getString("computers", null) ?: return emptyList()
        val rows = JSONArray(saved)
        return List(rows.length()) { rows.getJSONObject(it) }.map {
            Computer(it.getString("id"), it.getString("name"), it.getString("endpoint"), it.getString("token"))
        }
    }

    fun selected(): Computer? {
        val all = computers()
        val id = preferences.getString("selected", null)
        return all.firstOrNull { it.id == id } ?: all.firstOrNull()
    }

    fun select(id: String) {
        preferences.edit().putString("selected", id).apply()
    }

    fun add(computer: Computer) {
        write(computers() + computer)
        select(computer.id)
    }

    fun remove(id: String) {
        write(computers().filter { it.id != id })
    }

    private fun write(rows: List<Computer>) {
        val array = JSONArray()
        rows.forEach {
            array.put(JSONObject().put("id", it.id).put("name", it.name).put("endpoint", it.endpoint).put("token", it.token))
        }
        preferences.edit().putString("computers", array.toString()).apply()
    }

    var notifications: Boolean
        get() = preferences.getBoolean("notifications", false)
        set(value) = preferences.edit().putBoolean("notifications", value).apply()

    /** PC ごとの通知済みの状態。スレッドの key と状態・承認件数の組。 */
    fun observed(id: String): Map<String, String> {
        val saved = preferences.getString("observed:$id", null) ?: return emptyMap()
        val fields = JSONObject(saved)
        return fields.keys().asSequence().associateWith { fields.getString(it) }
    }

    fun observe(id: String, value: Map<String, String>) {
        preferences.edit().putString("observed:$id", JSONObject(value).toString()).apply()
    }
}
