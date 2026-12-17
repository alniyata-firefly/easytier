package com.plugin.vpnservice

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.content.Context
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.content.pm.ServiceInfo
import android.content.pm.PackageManager
import androidx.core.app.NotificationCompat
import android.system.OsConstants.AF_INET6
import java.net.InetAddress
import java.util.Arrays

import app.tauri.plugin.JSObject
import org.json.JSONArray

class TauriVpnService : VpnService() {
    companion object {
        @JvmField var triggerCallback: (String, JSObject) -> Unit = { _, _ -> }
        @JvmField var self: TauriVpnService? = null
        @JvmField var ipv4Addr: String? = null
        @JvmField var ipv4Addrs: Array<String> = emptyArray()
        @JvmField var routes: Array<String> = emptyArray()
        @JvmField var dns: String? = null

        const val IPV4_ADDR = "IPV4_ADDR"
        const val IPV4_ADDRS = "IPV4_ADDRS"
        const val ROUTES = "ROUTES"
        const val DNS = "DNS"
        const val DISALLOWED_APPLICATIONS = "DISALLOWED_APPLICATIONS"
        const val MTU = "MTU"
        const val REQUEST_ID = "REQUEST_ID"
        const val INSTANCE_ID = "INSTANCE_ID"

        // 所有状态切换与快照读取均在 Android 主线程执行；仅收到 start/stop 排队回执并不代表服务已真正建立或退出。
        private var state = "stopped"
        private var requestId: String? = null
        private var instanceId: String? = null
        private var establishedFd: Int? = null
        private var errorMsg: String? = null
        private var stopReason: String? = null

        fun beginStart(request: String, instance: String): Boolean {
            if (state != "stopped" || self != null) return false
            requestId = request
            instanceId = instance
            errorMsg = null
            stopReason = null
            establishedFd = null
            state = "starting"
            return true
        }

        fun startRejected(request: String, error: String) {
            if (requestId != request) return
            errorMsg = error
            if (self == null) state = "stopped"
        }

        fun requestStop(context: Context) {
            if (state == "stopped" && self == null) return
            state = "stopping"
            establishedFd = null
            self?.closeTunnel()
            val stopping = context.stopService(Intent(context, TauriVpnService::class.java))
            // 返回 false 且 self 为空也覆盖已取消的待启动请求；真正运行过的服务仅以 onDestroy 确认停止。
            if (!stopping && self == null) state = "stopped"
        }

        fun statusSnapshot(): JSObject = JSObject().also {
            it.put("state", state)
            it.put("running", state != "stopped")
            it.put("requestId", requestId)
            it.put("instanceId", instanceId)
            it.put("established", state == "established" && establishedFd != null)
            it.put("fd", if (state == "established") establishedFd else null)
            it.put("errorMsg", errorMsg)
            it.put("stopReason", stopReason)
            it.put("ipv4Addr", ipv4Addr)
            it.put("ipv4Addrs", JSONArray(ipv4Addrs.toList()))
            it.put("routes", JSONArray(routes.toList()))
            it.put("dns", dns)
        }

        private const val NOTIFICATION_CHANNEL_ID = "easytier_vpn_channel"
        private const val NOTIFICATION_ID = 1356

        // 该偏好仅控制管理端保活服务，VPN/TUN 开关由 Rust 侧持有。
        private const val CLIENT_PREFERENCES = "easytier_client_lifecycle"
        private const val CLIENT_ENABLED = "enabled"

        fun isClientEnabled(context: Context): Boolean =
            context.getSharedPreferences(CLIENT_PREFERENCES, Context.MODE_PRIVATE)
                .getBoolean(CLIENT_ENABLED, false)

        fun clientForegroundPolicy(context: Context): ClientForegroundPolicy =
            ClientForegroundPolicy(
                readEnabled = { isClientEnabled(context) },
                writeEnabled = { enabled ->
                    context.getSharedPreferences(CLIENT_PREFERENCES, Context.MODE_PRIVATE)
                        .edit().putBoolean(CLIENT_ENABLED, enabled).apply()
                },
                updateService = { enabled -> updateMainForegroundService(context, enabled) },
                readVpnRunning = { self?.foregroundActive == true },
            )

        private fun updateMainForegroundService(context: Context, enabled: Boolean) {
            val services = context.packageManager
                .getPackageInfo(context.packageName, PackageManager.GET_SERVICES)
                .services.orEmpty()
                .filter { it.name?.substringAfterLast('.') == "MainForegroundService" }
            check(services.size == 1) {
                "Expected exactly one MainForegroundService in the application manifest"
            }
            val intent = Intent().setClassName(context.packageName, services.single().name)
            if (!enabled) {
                context.stopService(intent)
            } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }
    }

    private var vpnInterface: ParcelFileDescriptor? = null
    private var foregroundActive = false
    private var ownedRequestId: String? = null
    private var ownedInstanceId: String? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val request = intent?.getStringExtra(REQUEST_ID)
        val instance = intent?.getStringExtra(INSTANCE_ID)
        if (request == null || instance == null || request != requestId || instance != instanceId
            || state != "starting") {
            // 拒绝已取消或过期的 intent，避免旧的排队 intent 晚到时误停新建立的会话。
            if (state == "stopped" || state == "stopping") {
                state = "stopping"
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && !foregroundActive) {
                    try {
                        startVpnForegroundService()
                    } catch (_: Exception) {
                        // Android O 及以上停止前尽力提升为前台服务，避免触发系统超时崩溃。
                    }
                    stopForeground(STOP_FOREGROUND_REMOVE)
                    foregroundActive = false
                }
                stopSelf()
            }
            return START_NOT_STICKY
        }
        ownedRequestId = request
        ownedInstanceId = instance
        var failureStage = "vpn_foreground_start_failed"
        try {
            startVpnForegroundService()
            failureStage = "vpn_tun_start_failed"
            val args = intent?.extras
            ipv4Addrs = getIpv4Addrs(args)
            ipv4Addr = args?.getString(IPV4_ADDR) ?: ipv4Addrs.firstOrNull()
            routes = args?.getStringArray(ROUTES) ?: emptyArray()
            dns = args?.getString(DNS)
            val descriptor = createVpnInterface(args)
            vpnInterface = descriptor
            establishedFd = descriptor.fd
            state = "established"
            triggerCallback("vpn_service_start", statusSnapshot())
            EasyTierVpnTileService.requestStateUpdate(this)
            return START_STICKY
        } catch (_: Exception) {
            errorMsg = failureStage
            state = "stopping"
            closeTunnel()
            stopForeground(STOP_FOREGROUND_REMOVE)
            foregroundActive = false
            stopSelf()
            return START_NOT_STICKY
        }
    }

    override fun onCreate() {
        super.onCreate()
        self = this
        println("vpn on create")
    }

    override fun onDestroy() {
        closeTunnel()
        val isCurrent = self === this
        if (isCurrent) {
            self = null
            establishedFd = null
            state = "stopped"
            clearStatus()
            try {
                // 在当前前台服务仍活跃时拉起 MainForegroundService，保留 Android 12+ 的前台服务启动资格。
                clientForegroundPolicy(this).onVpnChanged(false)
            } catch (_: Exception) {
                if (errorMsg == null) errorMsg = "client_foreground_start_failed"
            }
        }
        stopForeground(STOP_FOREGROUND_REMOVE)
        foregroundActive = false
        if (isCurrent) {
            triggerCallback("vpn_service_stop", statusSnapshot())
        }
        EasyTierVpnTileService.requestStateUpdate(this)
        super.onDestroy()
    }

    override fun onRevoke() {
        // Android 可能在 Binder 线程回调权限吊销，需切回主线程与启停及快照操作串行化。
        if (Looper.myLooper() == Looper.getMainLooper()) {
            revokeOnMain()
        } else {
            Handler(Looper.getMainLooper()).post { revokeOnMain() }
        }
    }

    private fun revokeOnMain() {
        // 仅由系统吊销触发，保留 self 直至 onDestroy，防止 getVpnStatus 过早确认停止完成。
        val revokedCurrent = self === this
        if (revokedCurrent) {
            state = "stopping"
            stopReason = "system_revoked"
        }
        closeTunnel()
        if (revokedCurrent) {
            try {
                clientForegroundPolicy(this).onVpnChanged(false)
            } catch (_: Exception) {
                if (errorMsg == null) errorMsg = "client_foreground_start_failed"
            }
        }
        stopForeground(STOP_FOREGROUND_REMOVE)
        foregroundActive = false
        try {
            // 在 onDestroy 前提前通知，防止在途路由更新重新拉起已被系统吊销权限的 VPN。
            if (revokedCurrent) triggerCallback("vpn_service_stop", statusSnapshot())
        } finally {
            stopSelf()
            super.onRevoke()
        }
    }

    private fun closeTunnel() {
        val descriptor = vpnInterface
        vpnInterface = null
        if (self === this && ownedRequestId == requestId && ownedInstanceId == instanceId) {
            establishedFd = null
        }
        try {
            descriptor?.close()
        } catch (_: Exception) {
            if (self === this) errorMsg = "vpn_stop_failed"
        }
    }

    private fun clearStatus() {
        ipv4Addr = null
        ipv4Addrs = emptyArray()
        routes = emptyArray()
        dns = null
    }

    private fun startVpnForegroundService() {
        createNotificationChannel()

        val launchIntent = packageManager.getLaunchIntentForPackage(packageName)?.apply {
            addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        }
        val contentIntent = launchIntent?.let {
            PendingIntent.getActivity(
                this,
                0,
                it,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
        }
        val notification = NotificationCompat.Builder(this, NOTIFICATION_CHANNEL_ID)
            .setSmallIcon(R.drawable.vpn_tile_icon)
            .setContentTitle("EasyTier VPN is running")
            .setContentText("VPN connection is active")
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setCategory(NotificationCompat.CATEGORY_SERVICE)
            .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
            .apply { contentIntent?.let(::setContentIntent) }
            .build()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(
                NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE,
            )
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }

        foregroundActive = true
        // 当前 VPN 前台服务已接管进程保活，关闭无 TUN 保活服务以避免重复通知。
        clientForegroundPolicy(this).onVpnChanged(true)
    }

    private fun createNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val channel = NotificationChannel(
                NOTIFICATION_CHANNEL_ID,
                "EasyTier VPN",
                NotificationManager.IMPORTANCE_LOW,
            )
            getSystemService(NotificationManager::class.java).createNotificationChannel(channel)
        }
    }

    private fun getIpv4Addrs(args: Bundle?): Array<String> {
        val ipv4Addrs = args
            ?.getStringArray(IPV4_ADDRS)
            ?.filter { it.isNotBlank() }
            ?.toTypedArray()
            ?: emptyArray()
        if (ipv4Addrs.isNotEmpty()) {
            return ipv4Addrs
        }

        return listOfNotNull(args?.getString(IPV4_ADDR)?.takeIf { it.isNotBlank() }).toTypedArray()
    }

    private fun createVpnInterface(args: Bundle?): ParcelFileDescriptor {
        val builder = Builder()
            .setSession("TauriVpnService")
            .setBlocking(false)

        val mtu = args?.getInt(MTU, 1500)?.takeIf { it > 0 } ?: 1500
        val ipv4Addrs = getIpv4Addrs(args)
        val dns: String? = args?.getString(DNS)
        val routes = args?.getStringArray(ROUTES) ?: emptyArray()
        val disallowedApplications = args?.getStringArray(DISALLOWED_APPLICATIONS) ?: emptyArray()

        println("vpn create vpn interface. mtu: $mtu, ipv4Addrs: ${java.util.Arrays.toString(ipv4Addrs)}, dns:" +
            "$dns, routes: ${java.util.Arrays.toString(routes)}," +
            "disallowedApplications:  ${java.util.Arrays.toString(disallowedApplications)}")

        for (ipv4Addr in ipv4Addrs) {
            val ipParts = ipv4Addr.split("/")
            if (ipParts.size != 2) throw IllegalArgumentException("Invalid IP addr string")
            builder.addAddress(ipParts[0], ipParts[1].toInt())
        }
        builder.allowFamily(AF_INET6)

        builder.setMtu(mtu)
        dns?.let { builder.addDnsServer(it) }

        for (route in routes) {
            val ipParts = route.split("/")
            if (ipParts.size != 2) throw IllegalArgumentException("Invalid route cidr string")
            builder.addRoute(ipParts[0], ipParts[1].toInt())
        }
        
        // 实际安装的 applicationId 可能与 Kotlin 命名空间不同（如独立签名包），始终按运行时 packageName 绕过自身隧道流量。
        for (app in (disallowedApplications.toList() + packageName).distinct()) {
            try {
                builder.addDisallowedApplication(app)
            } catch (_: PackageManager.NameNotFoundException) {
                // 可选排除的应用可能已卸载，无法产生流量，不应阻塞 VPN 启动。
                android.util.Log.w("EasyTierVpn", "Skipping an unavailable excluded application")
            }
        }

        return builder.also {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                it.setMetered(false)
            }
        }
        .establish()
        ?: throw IllegalStateException("Failed to init VpnService")
    }
}
