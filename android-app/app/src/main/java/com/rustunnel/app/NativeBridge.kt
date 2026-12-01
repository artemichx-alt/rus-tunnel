package com.rustunnel.app

object NativeBridge {
    init {
        System.loadLibrary("core_android")
    }

    external fun startClient(
        host: String,
        port: Int,
        token: String,
        socksBind: String,
        useYamux: Boolean
    ): String

    external fun stopClient()
    external fun getStats(): LongArray
    external fun pingServer(host: String, port: Int): Long
    external fun startTun(configPath: String, tunFd: Int): Int
    external fun stopTun()
}
