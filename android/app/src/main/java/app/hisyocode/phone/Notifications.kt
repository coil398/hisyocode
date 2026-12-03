package app.hisyocode.phone

import android.Manifest
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import androidx.work.CoroutineWorker
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import java.util.concurrent.TimeUnit

private const val CHANNEL = "threads"
private const val WORK = "poll"

/** 完了・失敗・承認待ちを定期的に確かめて通知する。更新間隔は Android が決める。 */
class PollWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val store = Store(applicationContext)
        val computer = store.selected() ?: return Result.success()
        val projects = try {
            Projects.load(computer)
        } catch (_: RemoteException) {
            return Result.retry()
        }
        val before = store.observed(computer.id)
        val now = projects.flatMap { it.threads }.associate { it.key to "${it.status}:${it.approvalCount}" }
        projects.flatMap { it.threads }.filter { it.notifiable && before[it.key] != now[it.key] && before.isNotEmpty() }
            .forEach { notify(applicationContext, computer, it) }
        store.observe(computer.id, now)
        return Result.success()
    }
}

object Projects {
    fun load(computer: Computer): List<Project> = Project.list(Remote.call(computer, "phone.list"))
}

fun scheduleNotifications(context: Context, enabled: Boolean) {
    val work = WorkManager.getInstance(context)
    if (enabled) {
        work.enqueueUniquePeriodicWork(WORK, ExistingPeriodicWorkPolicy.UPDATE, PeriodicWorkRequestBuilder<PollWorker>(15, TimeUnit.MINUTES).build())
    } else {
        work.cancelUniqueWork(WORK)
    }
}

fun notificationsAllowed(context: Context): Boolean =
    android.os.Build.VERSION.SDK_INT < 33 ||
        ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED

private fun notify(context: Context, computer: Computer, thread: ThreadSummary) {
    if (!notificationsAllowed(context)) return
    val manager = context.getSystemService(NotificationManager::class.java)
    manager.createNotificationChannel(NotificationChannel(CHANNEL, "スレッド", NotificationManager.IMPORTANCE_DEFAULT))
    val open = Intent(context, MainActivity::class.java)
        .putExtra("device", computer.id)
        .putExtra("thread", thread.key)
        .putExtra("threadId", thread.threadId)
        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP)
    val pending = PendingIntent.getActivity(context, thread.key.hashCode(), open, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
    val text = when (thread.status) {
        "waitingApproval" -> "承認が必要です"
        "failed" -> "失敗しました"
        else -> "完了しました"
    }
    val notification = NotificationCompat.Builder(context, CHANNEL)
        .setSmallIcon(android.R.drawable.ic_dialog_info)
        .setContentTitle(thread.title)
        .setContentText(text)
        .setContentIntent(pending)
        .setAutoCancel(true)
        .build()
    NotificationManagerCompat.from(context).notify(thread.key.hashCode(), notification)
}
