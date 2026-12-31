package li.rajeshgo.sm.data.remote

import android.os.Build
import okhttp3.OkHttpClient
import java.net.InetAddress
import java.net.Socket
import javax.net.ssl.SSLParameters
import javax.net.ssl.SSLSocket
import javax.net.ssl.SSLSocketFactory

// Android 17 added this public API. Keep building with SDK 35 until the toolchain moves.
private val setNamedGroups by lazy {
    try {
        SSLParameters::class.java.getMethod("setNamedGroups", Array<String>::class.java)
    } catch (_: NoSuchMethodException) {
        null
    }
}

internal fun OkHttpClient.preferHybridTls(): OkHttpClient {
    if (Build.VERSION.SDK_INT < 37) return this
    val setter = setNamedGroups ?: return this
    val trust = x509TrustManager ?: return this
    val factory = HybridSocketFactory(sslSocketFactory) { parameters, groups ->
        setter.invoke(parameters, groups as Any)
    }
    return newBuilder().sslSocketFactory(factory, trust).build()
}

// Keep the original client key manager and return the platform socket itself so
// OkHttp can still configure the server name and HTTP/2 before the handshake.
internal class HybridSocketFactory(
    private val delegate: SSLSocketFactory,
    private val setGroups: (SSLParameters, Array<String>) -> Unit,
) : SSLSocketFactory() {
    private fun configure(socket: Socket): Socket {
        if (socket !is SSLSocket) return socket
        try {
            val parameters = socket.sslParameters
            setGroups(parameters, arrayOf("X25519MLKEM768", "X25519", "P-256", "P-384"))
            socket.sslParameters = parameters
        } catch (_: ReflectiveOperationException) {
            // A provider without the optional setter keeps its defaults.
        } catch (_: IllegalArgumentException) {
            // The provider rejected the group list before the handshake.
        } catch (_: UnsupportedOperationException) {
            // Some providers do not implement named group selection.
        }
        return socket
    }

    override fun getDefaultCipherSuites() = delegate.defaultCipherSuites
    override fun getSupportedCipherSuites() = delegate.supportedCipherSuites
    override fun createSocket() = configure(delegate.createSocket())
    override fun createSocket(s: Socket, host: String, port: Int, autoClose: Boolean) =
        configure(delegate.createSocket(s, host, port, autoClose))
    override fun createSocket(host: String, port: Int) = configure(delegate.createSocket(host, port))
    override fun createSocket(host: String, port: Int, local: InetAddress, localPort: Int) =
        configure(delegate.createSocket(host, port, local, localPort))
    override fun createSocket(host: InetAddress, port: Int) = configure(delegate.createSocket(host, port))
    override fun createSocket(host: InetAddress, port: Int, local: InetAddress, localPort: Int) =
        configure(delegate.createSocket(host, port, local, localPort))
}
