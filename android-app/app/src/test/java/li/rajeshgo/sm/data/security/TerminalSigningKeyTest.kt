package li.rajeshgo.sm.data.security

import java.security.KeyFactory
import java.security.MessageDigest
import java.security.Security
import java.security.Signature
import java.security.spec.X509EncodedKeySpec
import java.util.Base64
import javax.crypto.AEADBadTagException
import javax.crypto.KeyGenerator
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import li.rajeshgo.sm.data.model.MobileAttachTicketRequest
import org.bouncycastle.jce.provider.BouncyCastleProvider
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class TerminalSigningKeyTest {
    private val provider = BouncyCastleProvider()

    private fun wrappingKey() = KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()

    @Test
    fun restoredKeySignsBothV1TranscriptsWithoutChangingSystemProviders() {
        val installed = Security.getProvider("BC")
        val key = TerminalSigningKey.generate()
        val nonce = key.bind("random")
        val ticket = "SM-MOBILE-TERMINAL-TICKET-V1\nPOST\n/path\nid\nuser\nphone\n123\n$nonce"
        val socket = "SM-MOBILE-TERMINAL-WS-V1\nticket\nid\nuser\nphone\nfresh"
        val proof = key.ticket(ticket)
        val der = Base64.getDecoder().decode(proof.publicKey)
        assertEquals(1974, der.size)
        val fingerprint = Base64.getUrlEncoder().withoutPadding()
            .encodeToString(MessageDigest.getInstance("SHA-256").digest(der))
        assertEquals("random.$fingerprint", nonce)
        val verifier = Signature.getInstance("ML-DSA-65", provider)
        verifier.initVerify(KeyFactory.getInstance("ML-DSA-65", provider).generatePublic(X509EncodedKeySpec(der)))
        fun verifies(text: String, encoded: String): Boolean {
            val bytes = Base64.getDecoder().decode(encoded)
            assertEquals(3309, bytes.size)
            verifier.update(text.toByteArray())
            return verifier.verify(bytes)
        }
        assertTrue(verifies(ticket, proof.signature))
        val wrapping = wrappingKey()
        val sealed = key.seal(wrapping, "phone")
        val restored = TerminalSigningKey.open(wrapping, "phone", sealed)
        assertEquals(nonce, restored.bind("random"))
        assertNotEquals(nonce, restored.bind("fresh"))
        val signature = restored.sign(socket)
        assertTrue(verifies(socket, signature))
        assertFalse(verifies(ticket, signature))
        assertFalse(verifies(socket, proof.signature))
        assertSame(installed, Security.getProvider("BC"))

        val body = Json.encodeToString(MobileAttachTicketRequest(mlDsa65 = proof))
        assertTrue(body.length < 12 * 1024)
        val extension = Json.parseToJsonElement(body).jsonObject.getValue("ml_dsa_65").jsonObject
        assertEquals(proof.signature, extension.getValue("signature").jsonPrimitive.content)
        assertEquals(proof.publicKey, extension.getValue("public_key").jsonPrimitive.content)
        assertEquals("{}", Json.encodeToString(MobileAttachTicketRequest()))
    }

    @Test
    fun sealedKeyRejectsCorruptionAndChangesOfDeviceOrWrappingKey() {
        val wrapping = wrappingKey()
        val key = TerminalSigningKey.generate()
        val sealed = key.seal(wrapping, "phone")
        assertFalse(sealed.contentEquals(key.seal(wrapping, "phone")))
        assertThrows(AEADBadTagException::class.java) { TerminalSigningKey.open(wrapping, "other", sealed) }
        assertThrows(AEADBadTagException::class.java) { TerminalSigningKey.open(wrappingKey(), "phone", sealed) }
        sealed[sealed.lastIndex] = (sealed.last().toInt() xor 1).toByte()
        assertThrows(AEADBadTagException::class.java) { TerminalSigningKey.open(wrapping, "phone", sealed) }
        assertThrows(IllegalArgumentException::class.java) { TerminalSigningKey.open(wrapping, "phone", ByteArray(1)) }
    }
}
