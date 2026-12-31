package li.rajeshgo.sm.data.remote

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Test
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLSocket

class HybridSocketFactoryTest {
    private val delegate = SSLContext.getDefault().socketFactory

    @Test fun prefersHybridAndKeepsClassicalFallbacksOnEachSocket() {
        val offered = mutableListOf<List<String>>()
        val factory = HybridSocketFactory(delegate) { parameters, groups ->
            offered.add(groups.toList())
            // Use a JVM-supported parameter to check that the copy is applied.
            parameters.protocols = arrayOf("TLSv1.2")
        }
        repeat(2) {
            (factory.createSocket() as SSLSocket).use {
                assertArrayEquals(arrayOf("TLSv1.2"), it.enabledProtocols)
                assertFalse(it.isConnected)
            }
        }
        assertEquals(List(2) { listOf("X25519MLKEM768", "X25519", "P-256", "P-384") }, offered)
    }

    @Test fun incompatibleProviderKeepsDefaultParameters() {
        val factory = HybridSocketFactory(delegate) { parameters, _ ->
            parameters.protocols = emptyArray()
            throw IllegalArgumentException("unsupported group")
        }
        (delegate.createSocket() as SSLSocket).use { original ->
            (factory.createSocket() as SSLSocket).use { actual ->
                assertArrayEquals(original.enabledProtocols, actual.enabledProtocols)
                assertArrayEquals(original.enabledCipherSuites, actual.enabledCipherSuites)
            }
        }
    }
}
