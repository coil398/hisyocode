package app.hisyocode.phone

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.core.content.IntentCompat
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject

/** 共有メニューの宛先。選んだ会話へ、画像・テキスト・テキストファイルを送る。 */
class ShareActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val shared = read(intent)
        val store = Store(this)
        setContent { MaterialTheme { ShareScreen(store, shared) } }
    }

    private fun read(intent: Intent): Shared {
        val text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString().orEmpty()
        val uris = if (intent.action == Intent.ACTION_SEND_MULTIPLE) {
            IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java).orEmpty()
        } else {
            listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))
        }
        return Shared(text, uris)
    }

    @Composable
    private fun ShareScreen(store: Store, shared: Shared) {
        val computer = remember { store.selected() }
        var projects by remember { mutableStateOf<List<Project>?>(null) }
        var error by remember { mutableStateOf<String?>(if (computer == null) "先に hisyocode のアプリで PC をつないでください" else null) }
        var sending by remember { mutableStateOf(false) }
        val scope = rememberCoroutineScope()
        LaunchedEffect(computer) {
            if (computer == null) return@LaunchedEffect
            try {
                projects = withContext(Dispatchers.IO) { Projects.load(computer) }
            } catch (failure: RemoteException) {
                error = failure.message
            }
        }
        Column(Modifier.padding(16.dp)) {
            Text("会話に送る", style = MaterialTheme.typography.titleMedium)
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            LazyColumn {
                projects?.forEach { project ->
                    item { Text(project.name, style = MaterialTheme.typography.titleSmall, modifier = Modifier.padding(top = 12.dp, bottom = 4.dp)) }
                    items(project.threads) { thread ->
                        Text(thread.title, Modifier.fillMaxWidth().clickable(enabled = !sending) {
                            scope.launch {
                                sending = true
                                try {
                                    withContext(Dispatchers.IO) {
                                        val body = thread.target().put("sendId", UUID.randomUUID().toString())
                                            .put("parts", promptParts(contentResolver, shared)).put("now", false).put("options", JSONObject())
                                        Remote.call(computer!!, "phone.send", body)
                                    }
                                    startActivity(
                                        Intent(this@ShareActivity, MainActivity::class.java)
                                            .putExtra("thread", thread.key).putExtra("threadId", thread.threadId)
                                            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP),
                                    )
                                    finish()
                                } catch (failure: RemoteException) {
                                    error = failure.message
                                    sending = false
                                }
                            }
                        }.padding(vertical = 12.dp))
                        HorizontalDivider()
                    }
                }
            }
        }
    }
}
