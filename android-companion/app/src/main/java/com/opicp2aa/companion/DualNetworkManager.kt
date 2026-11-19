package com.opicp2aa.companion

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import okhttp3.Dns
import okhttp3.OkHttpClient
import java.io.IOException
import java.net.Inet4Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.TimeUnit

data class DualNetworkState(
    val wifiAvailable: Boolean = false,
    val wifiLocalIp: String? = null,
    val cellularAvailable: Boolean = false,
    val boardConnected: Boolean = false,
    val boardHost: String = CastProtocol.DEFAULT_HOST,
    val boardPort: Int = CastProtocol.DEFAULT_PORT
) {
    val internetRouteLabel: String
        get() = if (cellularAvailable) "4G/5G Cellular (Dual-Link)" else "Default Internet Fallback"

    val boardRouteLabel: String
        get() = if (wifiAvailable) {
            "Wi-Fi (${wifiLocalIp ?: "AP"}) -> $boardHost:$boardPort"
        } else {
            "Waiting for OPi-CP2AA Wi-Fi"
        }
}

/**
 * Splits phone traffic cleanly across two interfaces when connected to the headless OPi-CP2AA AP:
 * - Board `0xC2AA` TCP `:5290` binds onto [NetworkCapabilities.TRANSPORT_WIFI].
 * - YouTube / ExoPlayer HTTP & DNS bind onto [NetworkCapabilities.TRANSPORT_CELLULAR] via
 *   `requestNetwork`, keeping 4G/5G alive even while Wi-Fi has no internet gateway, and falling
 *   back cleanly to the default network when cellular is unavailable.
 */
class DualNetworkManager(context: Context) {
    private val appContext = context.applicationContext
    private val cm = appContext.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager

    @Volatile
    private var wifiNetwork: Network? = null

    @Volatile
    private var cellularNetwork: Network? = null

    @Volatile
    private var cachedHttpClient: OkHttpClient = buildHttpClient(null)

    private val _state = MutableStateFlow(DualNetworkState())
    val state: StateFlow<DualNetworkState> = _state.asStateFlow()

    private var started = false

    private val wifiCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            wifiNetwork = network
            updateState()
        }

        override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
            if (wifiNetwork == network || wifiNetwork == null) {
                wifiNetwork = network
                val ipv4 = linkProperties.linkAddresses
                    .map { it.address }
                    .filterIsInstance<Inet4Address>()
                    .firstOrNull { !it.isLoopbackAddress }
                    ?.hostAddress
                _state.value = _state.value.copy(
                    wifiAvailable = true,
                    wifiLocalIp = ipv4
                )
            }
        }

        override fun onLost(network: Network) {
            if (wifiNetwork == network) {
                wifiNetwork = null
                _state.value = _state.value.copy(wifiAvailable = false, wifiLocalIp = null)
            }
        }
    }

    private val cellularCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            cellularNetwork = network
            rebuildHttpClient()
            updateState()
        }

        override fun onLost(network: Network) {
            if (cellularNetwork == network) {
                cellularNetwork = null
                rebuildHttpClient()
                updateState()
            }
        }

        override fun onUnavailable() {
            cellularNetwork = null
            rebuildHttpClient()
            updateState()
        }
    }

    @Synchronized
    fun start() {
        if (started) return
        started = true

        val wifiReq = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        try {
            cm.registerNetworkCallback(wifiReq, wifiCallback)
        } catch (_: Exception) {
            // Ignored on restricted test environments
        }

        val cellReq = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        try {
            cm.requestNetwork(cellReq, cellularCallback)
        } catch (_: SecurityException) {
            // Fallback to passive callback if CHANGE_NETWORK_STATE unavailable
            try {
                cm.registerNetworkCallback(cellReq, cellularCallback)
            } catch (_: Exception) {
            }
        } catch (_: Exception) {
        }
    }

    @Synchronized
    fun stop() {
        if (!started) return
        started = false
        try {
            cm.unregisterNetworkCallback(wifiCallback)
        } catch (_: Exception) {
        }
        try {
            cm.unregisterNetworkCallback(cellularCallback)
        } catch (_: Exception) {
        }
        wifiNetwork = null
        cellularNetwork = null
        rebuildHttpClient()
        updateState()
    }

    fun setBoardConnected(connected: Boolean) {
        _state.value = _state.value.copy(boardConnected = connected)
    }

    fun httpClient(): OkHttpClient = cachedHttpClient

    fun activeCellularNetwork(): Network? = cellularNetwork

    fun activeWifiNetwork(): Network? = wifiNetwork

    @Throws(IOException::class)
    fun openBoardSocket(
        host: String = CastProtocol.DEFAULT_HOST,
        port: Int = CastProtocol.DEFAULT_PORT,
        timeoutMs: Int = 4000
    ): Socket {
        val net = wifiNetwork
        val socket = try {
            net?.socketFactory?.createSocket() ?: Socket()
        } catch (_: Exception) {
            Socket()
        }
        try {
            socket.tcpNoDelay = true
            socket.keepAlive = true
            socket.soTimeout = 10_000
            socket.connect(InetSocketAddress(host, port), timeoutMs)
            return socket
        } catch (e: IOException) {
            try {
                socket.close()
            } catch (_: Exception) {
            }
            if (net != null) {
                // Retry once via explicit bindSocket in case OEM socketFactory had a quirk
                val fallback = Socket()
                try {
                    net.bindSocket(fallback)
                    fallback.tcpNoDelay = true
                    fallback.keepAlive = true
                    fallback.soTimeout = 10_000
                    fallback.connect(InetSocketAddress(host, port), timeoutMs)
                    return fallback
                } catch (e2: IOException) {
                    try {
                        fallback.close()
                    } catch (_: Exception) {
                    }
                    throw e2
                }
            }
            throw e
        }
    }

    private fun rebuildHttpClient() {
        cachedHttpClient = buildHttpClient(cellularNetwork)
    }

    private fun updateState() {
        _state.value = _state.value.copy(
            wifiAvailable = wifiNetwork != null,
            cellularAvailable = cellularNetwork != null
        )
    }

    private fun buildHttpClient(network: Network?): OkHttpClient {
        val builder = OkHttpClient.Builder()
            .connectTimeout(12, TimeUnit.SECONDS)
            .readTimeout(25, TimeUnit.SECONDS)
            .writeTimeout(15, TimeUnit.SECONDS)
            .followRedirects(true)
            .followSslRedirects(true)

        if (network != null) {
            builder.socketFactory(network.socketFactory)
            builder.dns(object : Dns {
                override fun lookup(hostname: String): List<InetAddress> {
                    return try {
                        network.getAllByName(hostname).toList()
                    } catch (_: Exception) {
                        Dns.SYSTEM.lookup(hostname)
                    }
                }
            })
        }
        return builder.build()
    }
}
