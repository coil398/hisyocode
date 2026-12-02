package app.hisyocode.phone

import android.Manifest
import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.horizontalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.Stop
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.journeyapps.barcodescanner.ScanContract
import com.journeyapps.barcodescanner.ScanOptions
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject

private suspend fun <T> io(block: () -> T): T = withContext(Dispatchers.IO) { block() }

private sealed interface Route {
    data object Home : Route
    data class Thread(val key: String, val threadId: String?) : Route
}

class MainActivity : ComponentActivity() {
    private var opened by mutableStateOf<Route.Thread?>(null)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        receive(intent)
        val store = Store(this)
        setContent {
            MaterialTheme { App(store, opened) { opened = null } }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        receive(intent)
    }

    private fun receive(intent: Intent) {
        val key = intent.getStringExtra("thread") ?: return
        intent.getStringExtra("device")?.let { Store(this).select(it) }
        opened = Route.Thread(key, intent.getStringExtra("threadId"))
    }
}

@Composable
private fun App(store: Store, notificationTarget: Route.Thread?, consumed: () -> Unit) {
    var computer by remember { mutableStateOf(store.selected()) }
    var route by remember { mutableStateOf<Route>(Route.Home) }
    LaunchedEffect(notificationTarget) {
        if (notificationTarget != null) {
            computer = store.selected()
            route = notificationTarget
            consumed()
        }
    }
    val current = computer
    if (current == null) {
        PairScreen(store) { computer = store.selected() }
        return
    }
    when (val shown = route) {
        Route.Home -> HomeScreen(store, current, onSwitch = { id ->
            store.select(id)
            computer = store.selected()
        }, onRemoved = { computer = store.selected() }, onPair = { computer = null }, onOpen = { route = Route.Thread(it.key, it.threadId) })
        is Route.Thread -> {
            BackHandler { route = Route.Home }
            ThreadScreen(current, shown) { route = Route.Home }
        }
    }
}

@Composable
private fun PairScreen(store: Store, paired: () -> Unit) {
    var link by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }
    val scope = rememberCoroutineScope()
    fun pair(text: String) {
        scope.launch {
            busy = true
            try {
                val parsed = PairingLink.parse(text)
                val device = io { Remote.pair(parsed, android.os.Build.MODEL) }
                store.add(Computer(device.deviceId, device.computerName.ifEmpty { parsed.endpoint }, parsed.endpoint, device.token))
                error = null
                paired()
            } catch (failure: RemoteException) {
                error = failure.message
            } finally {
                busy = false
            }
        }
    }
    val scanner = rememberLauncherForActivityResult(ScanContract()) { result -> result.contents?.let { link = it; pair(it) } }
    Scaffold { padding ->
        Column(Modifier.padding(padding).padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text("PC をつなぐ", style = MaterialTheme.typography.headlineSmall)
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            Button(onClick = { scanner.launch(ScanOptions().setBeepEnabled(false).setPrompt("")) }, enabled = !busy, modifier = Modifier.fillMaxWidth()) {
                Text("QR を読む")
            }
            OutlinedTextField(value = link, onValueChange = { link = it }, label = { Text("共有 URL") }, singleLine = true, modifier = Modifier.fillMaxWidth())
            OutlinedButton(onClick = { pair(link) }, enabled = !busy && link.isNotBlank(), modifier = Modifier.fillMaxWidth()) { Text("つなぐ") }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun HomeScreen(
    store: Store,
    computer: Computer,
    onSwitch: (String) -> Unit,
    onRemoved: () -> Unit,
    onPair: () -> Unit,
    onOpen: (ThreadSummary) -> Unit,
) {
    val context = androidx.compose.ui.platform.LocalContext.current
    var projects by remember(computer.id) { mutableStateOf<List<Project>?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var menu by remember { mutableStateOf(false) }
    var notifications by remember { mutableStateOf(store.notifications) }
    val scope = rememberCoroutineScope()
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        store.notifications = granted
        notifications = granted
        scheduleNotifications(context, granted)
    }
    LaunchedEffect(computer.id) {
        while (true) {
            try {
                projects = io { Projects.load(computer) }
                error = null
            } catch (failure: RemoteException) {
                error = failure.message
                if (failure.revoked) {
                    store.remove(computer.id)
                    onRemoved()
                    return@LaunchedEffect
                }
            }
            delay(2000)
        }
    }
    Scaffold(topBar = {
        TopAppBar(title = { Text(computer.name) }, actions = {
            IconButton(onClick = { menu = true }) { Icon(Icons.Default.MoreVert, contentDescription = "メニュー") }
            DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                store.computers().forEach { row ->
                    DropdownMenuItem(text = { Text(row.name) }, onClick = { menu = false; onSwitch(row.id) })
                }
                DropdownMenuItem(text = { Text("PC を追加") }, onClick = { menu = false; onPair() })
                DropdownMenuItem(text = { Text("この PC を外す") }, onClick = {
                    menu = false
                    scope.launch {
                        try {
                            io { Remote.call(computer, "phone.revoke") }
                        } catch (_: RemoteException) {
                        }
                        store.remove(computer.id)
                        onRemoved()
                    }
                })
            }
        })
    }) { padding ->
        LazyColumn(Modifier.padding(padding).fillMaxSize()) {
            item {
                Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                    Text("通知", Modifier.weight(1f))
                    Switch(checked = notifications, onCheckedChange = { enabled ->
                        if (enabled && !notificationsAllowed(context)) {
                            permission.launch(Manifest.permission.POST_NOTIFICATIONS)
                        } else {
                            store.notifications = enabled
                            notifications = enabled
                            scheduleNotifications(context, enabled)
                        }
                    })
                }
                error?.let { Text(it, color = MaterialTheme.colorScheme.error, modifier = Modifier.padding(horizontal = 16.dp)) }
            }
            projects?.forEach { project ->
                item { Text(project.name, style = MaterialTheme.typography.titleSmall, modifier = Modifier.padding(16.dp, 12.dp, 16.dp, 4.dp)) }
                items(project.threads) { thread ->
                    Row(Modifier.fillMaxWidth().clickable { onOpen(thread) }.padding(16.dp, 12.dp), verticalAlignment = Alignment.CenterVertically) {
                        Text(thread.title, Modifier.weight(1f), fontWeight = if (thread.unread) FontWeight.SemiBold else FontWeight.Normal, maxLines = 2)
                        Text(statusLabel(thread), style = MaterialTheme.typography.labelMedium)
                    }
                    HorizontalDivider()
                }
            }
        }
    }
}

private fun statusLabel(thread: ThreadSummary) = when (thread.status) {
    "running" -> "実行中"
    "waitingApproval" -> if (thread.approvalCount > 1) "承認待ち ${thread.approvalCount}" else "承認待ち"
    "failed" -> "失敗"
    "completed" -> "完了"
    "interrupted" -> "停止"
    else -> ""
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ThreadScreen(computer: Computer, route: Route.Thread, back: () -> Unit) {
    var detail by remember { mutableStateOf<Detail?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var draft by remember { mutableStateOf("") }
    var sending by remember { mutableStateOf(false) }
    val scope = rememberCoroutineScope()
    val target = JSONObject().put("key", route.key).apply { route.threadId?.let { put("threadId", it) } }
    val list = rememberLazyListState()

    suspend fun refresh() {
        detail = io { Detail.from(Remote.call(computer, "phone.detail", JSONObject(target.toString())) as JSONObject) }
        error = null
    }

    fun perform(method: String, fields: JSONObject) {
        scope.launch {
            try {
                io { Remote.call(computer, method, fields) }
                refresh()
            } catch (failure: RemoteException) {
                error = failure.message
            }
        }
    }

    LaunchedEffect(route) {
        while (true) {
            try {
                refresh()
            } catch (failure: RemoteException) {
                error = failure.message
            } catch (_: CancellationException) {
                return@LaunchedEffect
            }
            delay(if (detail?.thread?.busy == true) 650 else 2000)
        }
    }
    val count = detail?.turns?.sumOf { it.items.size } ?: 0
    LaunchedEffect(count) { if (count > 0) list.scrollToItem(list.layoutInfo.totalItemsCount) }

    Scaffold(topBar = {
        TopAppBar(
            title = { Text(detail?.thread?.title ?: "スレッド", maxLines = 1) },
            navigationIcon = { IconButton(onClick = back) { Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "戻る") } },
        )
    }, modifier = Modifier.imePadding()) { padding ->
        Column(Modifier.padding(padding).fillMaxSize()) {
            LazyColumn(Modifier.weight(1f).fillMaxWidth(), state = list, contentPadding = androidx.compose.foundation.layout.PaddingValues(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                detail?.turns?.forEach { turn ->
                    items(turn.items.filter { it.text.isNotEmpty() || it.detail != null }) { item -> TurnItem(item) }
                }
                detail?.approvals?.let { approvals ->
                    items(approvals) { approval ->
                        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            Text(if (approval.kind == "input") "回答待ち" else "承認待ち", fontWeight = FontWeight.SemiBold)
                            if (approval.detail.isNotEmpty()) Code(approval.detail)
                            if (approval.buttons) {
                                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                    OutlinedButton(onClick = { perform("phone.approve", JSONObject(target.toString()).put("id", approval.id).put("allow", false)) }) { Text("拒否") }
                                    Button(onClick = { perform("phone.approve", JSONObject(target.toString()).put("id", approval.id).put("allow", true)) }) { Text("許可") }
                                }
                            }
                        }
                    }
                }
                detail?.queue?.let { queue ->
                    items(queue) { row ->
                        Row(verticalAlignment = Alignment.CenterVertically) {
                            Column(Modifier.weight(1f)) {
                                Text(row.text.ifEmpty { "写真 ${row.images} 枚" }, maxLines = 2)
                                row.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                            }
                            if (detail?.thread?.busy != true || detail?.canSendNow == true) {
                                TextButton(onClick = { perform("phone.queueNow", JSONObject().put("id", row.id)) }) { Text("今すぐ送る") }
                            }
                            TextButton(onClick = { perform("phone.queueRemove", JSONObject().put("id", row.id)) }) { Text("取り消す") }
                        }
                    }
                }
            }
            error?.let { Text(it, color = MaterialTheme.colorScheme.error, modifier = Modifier.padding(horizontal = 16.dp)) }
            if (detail?.canSend == true || detail?.canInterrupt == true) {
                Row(Modifier.fillMaxWidth().padding(8.dp), verticalAlignment = Alignment.Bottom) {
                    OutlinedTextField(value = draft, onValueChange = { draft = it }, label = { Text("メッセージ") }, modifier = Modifier.weight(1f), maxLines = 6, enabled = detail?.canSend == true)
                    if (detail?.canInterrupt == true) {
                        IconButton(onClick = { perform("phone.interrupt", JSONObject(target.toString())) }) { Icon(Icons.Default.Stop, contentDescription = "停止") }
                    }
                    IconButton(enabled = draft.isNotBlank() && !sending && detail?.canSend == true, onClick = {
                        val text = draft
                        scope.launch {
                            sending = true
                            try {
                                val parts = JSONArray().put(JSONObject().put("type", "text").put("text", text))
                                io {
                                    Remote.call(
                                        computer, "phone.send",
                                        JSONObject(target.toString()).put("sendId", UUID.randomUUID().toString()).put("parts", parts)
                                            .put("now", false).put("options", JSONObject()),
                                    )
                                }
                                if (draft == text) draft = ""
                                refresh()
                            } catch (failure: RemoteException) {
                                error = failure.message
                            } finally {
                                sending = false
                            }
                        }
                    }) { Icon(Icons.AutoMirrored.Filled.Send, contentDescription = "送る") }
                }
            }
        }
    }
}

@Composable
private fun TurnItem(item: Item) {
    when {
        item.kind == "user" -> Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.CenterEnd) {
            SelectionContainer { Text(item.text, Modifier.padding(8.dp)) }
        }
        item.isWork -> Column {
            Text(item.text, fontFamily = FontFamily.Monospace, fontSize = 12.sp)
            item.detail?.takeIf { it.isNotEmpty() }?.let { Code(it) }
        }
        else -> SelectionContainer { Text(item.text, color = if (item.kind == "error") MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface) }
    }
}

@Composable
private fun Code(text: String) {
    SelectionContainer {
        Text(text, Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()).padding(8.dp), fontFamily = FontFamily.Monospace, fontSize = 12.sp)
    }
}
