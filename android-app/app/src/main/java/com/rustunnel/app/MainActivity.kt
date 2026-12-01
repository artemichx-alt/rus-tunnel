package com.rustunnel.app

import android.app.Activity
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.VpnService
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Base64
import android.widget.Button
import android.widget.TextView
import android.widget.Toast
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import com.google.android.material.switchmaterial.SwitchMaterial
import com.google.android.material.textfield.TextInputEditText
import org.json.JSONObject
import kotlin.concurrent.thread

class MainActivity : AppCompatActivity() {

    private lateinit var etHost: TextInputEditText
    private lateinit var etPort: TextInputEditText
    private lateinit var etToken: TextInputEditText
    private lateinit var swYamux: SwitchMaterial
    private lateinit var btnToggle: Button
    private lateinit var btnPing: Button
    private lateinit var btnImport: Button
    private lateinit var tvStatus: TextView
    private lateinit var tvStats: TextView

    private val handler = Handler(Looper.getMainLooper())
    private val prefs by lazy { getSharedPreferences("rustunnel", Context.MODE_PRIVATE) }

    private val vpnPermLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { res ->
        if (res.resultCode == Activity.RESULT_OK) {
            startVpnService()
        } else {
            Toast.makeText(this, "Нет разрешения на VPN", Toast.LENGTH_SHORT).show()
        }
    }

    private val statsTicker = object : Runnable {
        override fun run() {
            updateUiState()
            handler.postDelayed(this, 1000)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        val rootView = findViewById<android.view.View>(android.R.id.content)
        androidx.core.view.ViewCompat.setOnApplyWindowInsetsListener(rootView) { v, insets ->
            val bars = insets.getInsets(
                androidx.core.view.WindowInsetsCompat.Type.systemBars() or
                androidx.core.view.WindowInsetsCompat.Type.displayCutout()
            )
            v.setPadding(bars.left, bars.top, bars.right, bars.bottom)
            insets
        }

        etHost = findViewById(R.id.etHost)
        etPort = findViewById(R.id.etPort)
        etToken = findViewById(R.id.etToken)
        swYamux = findViewById(R.id.swYamux)
        btnToggle = findViewById(R.id.btnToggle)
        btnPing = findViewById(R.id.btnPing)
        btnImport = findViewById(R.id.btnImport)
        tvStatus = findViewById(R.id.tvStatus)
        tvStats = findViewById(R.id.tvStats)
        tvStatus.setTextIsSelectable(true)

        etHost.setText(prefs.getString("host", "example.com"))
        etPort.setText(prefs.getInt("port", 4000).toString())
        etToken.setText(prefs.getString("token", ""))
        swYamux.isChecked = prefs.getBoolean("yamux", true)

        btnImport.setOnClickListener { importFromClipboard() }

        btnToggle.setOnClickListener {
            if (TunnelVpnService.isRunning) {
                val intent = Intent(this, TunnelVpnService::class.java).apply {
                    action = TunnelVpnService.ACTION_STOP
                }
                startService(intent)
            } else {
                savePrefs()
                val prep = VpnService.prepare(this)
                if (prep != null) {
                    vpnPermLauncher.launch(prep)
                } else {
                    startVpnService()
                }
            }
        }

        btnPing.setOnClickListener {
            val host = etHost.text?.toString()?.trim().orEmpty()
            val port = etPort.text?.toString()?.trim()?.toIntOrNull() ?: 4000
            tvStatus.text = "Статус: Проверка пинга..."
            thread {
                val resultText = try {
                    val ms = NativeBridge.pingServer(host, port)
                    if (ms >= 0) "Пинг (TLS 1.3): $ms мс" else "Ошибка пинга до $host:$port"
                } catch (t: Throwable) {
                    "CRASH: ${t::class.java.simpleName}: ${t.message}\nCause: ${t.cause?.message ?: "none"}"
                }
                runOnUiThread {
                    tvStatus.text = resultText
                }
            }
        }
    }

    override fun onResume() {
        super.onResume()
        handler.post(statsTicker)
    }

    override fun onPause() {
        super.onPause()
        handler.removeCallbacks(statsTicker)
    }

    private fun savePrefs() {
        prefs.edit()
            .putString("host", etHost.text?.toString()?.trim().orEmpty())
            .putInt("port", etPort.text?.toString()?.trim()?.toIntOrNull() ?: 4000)
            .putString("token", etToken.text?.toString().orEmpty())
            .putBoolean("yamux", swYamux.isChecked)
            .apply()
    }

    private fun startVpnService() {
        val intent = Intent(this, TunnelVpnService::class.java).apply {
            action = TunnelVpnService.ACTION_START
            putExtra(TunnelVpnService.EXTRA_HOST, etHost.text?.toString()?.trim().orEmpty())
            putExtra(TunnelVpnService.EXTRA_PORT, etPort.text?.toString()?.trim()?.toIntOrNull() ?: 4000)
            putExtra(TunnelVpnService.EXTRA_TOKEN, etToken.text?.toString().orEmpty())
            putExtra(TunnelVpnService.EXTRA_YAMUX, swYamux.isChecked)
        }
        startForegroundService(intent)
    }

    private fun importFromClipboard() {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val text = cm.primaryClip?.getItemAt(0)?.text?.toString()?.trim().orEmpty()
        if (!text.startsWith("rustunnel://")) {
            Toast.makeText(this, "В буфере нет ссылки rustunnel://", Toast.LENGTH_SHORT).show()
            return
        }
        try {
            val b64 = text.removePrefix("rustunnel://")
            val decoded = Base64.decode(b64, Base64.URL_SAFE or Base64.NO_WRAP or Base64.NO_PADDING)
            val json = JSONObject(String(decoded, Charsets.UTF_8))
            etHost.setText(json.optString("host", "example.com"))
            etPort.setText(json.optInt("port", 4000).toString())
            etToken.setText(json.optString("token", ""))
            swYamux.isChecked = json.optBoolean("use_yamux", true)
            savePrefs()
            Toast.makeText(this, "Профиль импортирован", Toast.LENGTH_SHORT).show()
        } catch (e: Exception) {
            Toast.makeText(this, "Ошибка импорта: ${e.message}", Toast.LENGTH_SHORT).show()
        }
    }

    private fun updateUiState() {
        val running = TunnelVpnService.isRunning
        btnToggle.text = if (running) "Отключиться" else "Подключиться"
        etHost.isEnabled = !running
        etPort.isEnabled = !running
        etToken.isEnabled = !running
        swYamux.isEnabled = !running

        if (running) {
            tvStatus.text = "Статус: Подключено (VPN)"
            try {
                val stats = NativeBridge.getStats()
                tvStats.text = "TX: ${fmtBytes(stats[0])} | RX: ${fmtBytes(stats[1])} | Сессий: ${stats[2]}"
            } catch (_: Throwable) {}
        } else if (TunnelVpnService.lastError != null) {
            tvStatus.text = "Ошибка: ${TunnelVpnService.lastError}"
        }
    }

    private fun fmtBytes(b: Long): String {
        val bf = b.toDouble()
        return when {
            bf >= 1024 * 1024 * 1024 -> String.format("%.2f GB", bf / (1024 * 1024 * 1024))
            bf >= 1024 * 1024 -> String.format("%.2f MB", bf / (1024 * 1024))
            bf >= 1024 -> String.format("%.1f KB", bf / 1024)
            else -> "$b B"
        }
    }
}
