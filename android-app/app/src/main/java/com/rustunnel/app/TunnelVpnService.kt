package com.rustunnel.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor
import androidx.core.app.NotificationCompat
import java.io.File

class TunnelVpnService : VpnService() {

    companion object {
        const val ACTION_START = "com.rustunnel.app.START"
        const val ACTION_STOP = "com.rustunnel.app.STOP"
        const val EXTRA_HOST = "host"
        const val EXTRA_PORT = "port"
        const val EXTRA_TOKEN = "token"
        const val EXTRA_YAMUX = "yamux"

        @Volatile
        var isRunning: Boolean = false
        @Volatile
        var lastError: String? = null
    }

    private var tunInterface: ParcelFileDescriptor? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopTunnel()
            stopSelf()
            return START_NOT_STICKY
        }

        val host = intent?.getStringExtra(EXTRA_HOST) ?: return START_NOT_STICKY
        val port = intent.getIntExtra(EXTRA_PORT, 4000)
        val token = intent.getStringExtra(EXTRA_TOKEN) ?: ""
        val useYamux = intent.getBooleanExtra(EXTRA_YAMUX, true)

        startForeground(1, buildNotification("Подключение к $host:$port..."))

        val res = NativeBridge.startClient(host, port, token, "127.0.0.1:1080", useYamux)
        if (res != "OK") {
            lastError = res
            stopTunnel()
            stopSelf()
            return START_NOT_STICKY
        }

        val builder = Builder()
            .setSession("RusTunnel")
            .setMtu(1500)
            .addAddress("10.0.0.2", 30)
            .addRoute("0.0.0.0", 0)
            .addDnsServer("1.1.1.1")
            .addDnsServer("8.8.8.8")

        try {
            builder.addDisallowedApplication(packageName)
        } catch (_: Exception) {}

        val pfd = builder.establish()
        if (pfd == null) {
            lastError = "Не удалось создать TUN-интерфейс"
            stopTunnel()
            stopSelf()
            return START_NOT_STICKY
        }
        tunInterface = pfd

        val cfgFile = File(filesDir, "tproxy.yml")
        cfgFile.writeText(
            """
            tunnel:
              mtu: 1500
            socks5:
              port: 1080
              address: '127.0.0.1'
              udp: 'tcp'
            misc:
              task-stack-size: 81920
              connect-timeout: 5000
              read-write-timeout: 60000
              log-level: warn
            """.trimIndent()
        )

        val rc = NativeBridge.startTun(cfgFile.absolutePath, pfd.fd)
        if (rc != 0) {
            lastError = "Ошибка запуска tun2socks (код $rc)"
            stopTunnel()
            stopSelf()
            return START_NOT_STICKY
        }

        lastError = null
        isRunning = true
        val nm = getSystemService(NotificationManager::class.java)
        nm.notify(1, buildNotification("Подключено: $host:$port"))
        return START_STICKY
    }

    private fun stopTunnel() {
        isRunning = false
        try {
            NativeBridge.stopTun()
        } catch (_: Throwable) {}
        try {
            NativeBridge.stopClient()
        } catch (_: Throwable) {}
        try {
            tunInterface?.close()
        } catch (_: Throwable) {}
        tunInterface = null
    }

    override fun onDestroy() {
        stopTunnel()
        super.onDestroy()
    }

    private fun buildNotification(text: String): Notification {
        val channelId = "rustunnel_vpn"
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val ch = NotificationChannel(
                channelId,
                "RusTunnel VPN",
                NotificationManager.IMPORTANCE_LOW
            )
            getSystemService(NotificationManager::class.java).createNotificationChannel(ch)
        }
        val pi = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE
        )
        return NotificationCompat.Builder(this, channelId)
            .setContentTitle("RusTunnel")
            .setContentText(text)
            .setSmallIcon(android.R.drawable.ic_lock_lock)
            .setContentIntent(pi)
            .setOngoing(true)
            .build()
    }
}
