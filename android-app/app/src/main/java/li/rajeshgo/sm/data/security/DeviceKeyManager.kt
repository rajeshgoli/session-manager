package li.rajeshgo.sm.data.security

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import android.util.Log
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.MessageDigest
import java.security.PrivateKey
import java.security.Signature
import java.security.spec.ECGenParameterSpec
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import li.rajeshgo.sm.data.model.TerminalSignature

data class DeviceProof(
    val deviceKeyId: String,
    val timestamp: String,
    val nonce: String,
    val signature: String,
    val mlDsa65: TerminalSignature? = null,
)

class SocketProof(val signature: String, val mlDsa65Signature: String?)

class DeviceKeyManager(private val context: Context? = null) {
    private val keyStore: KeyStore = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }

    fun deviceKeyId(): String {
        val publicKey = ensureKeyPair().certificate.publicKey.encoded
        val digest = MessageDigest.getInstance("SHA-256").digest(publicKey)
        return "android-${digest.take(8).joinToString("") { "%02x".format(it.toInt() and 0xff) }}"
    }

    fun publicKeyPem(): String {
        val publicKey = ensureKeyPair().certificate.publicKey.encoded
        val body = Base64.encodeToString(publicKey, Base64.NO_WRAP)
            .chunked(64)
            .joinToString("\n")
        return "-----BEGIN PUBLIC KEY-----\n$body\n-----END PUBLIC KEY-----"
    }

    suspend fun signTicketRequest(
        method: String,
        path: String,
        sessionId: String,
        actorEmail: String,
    ): DeviceProof = withContext(Dispatchers.IO) {
        val keyId = deviceKeyId()
        val key = signingKey(keyId, create = true)
        val timestamp = (System.currentTimeMillis() / 1000L).toString()
        val random = randomNonce()
        val nonce = optional { key?.bind(random) } ?: random
        val message = listOf(
            "SM-MOBILE-TERMINAL-TICKET-V1",
            method.uppercase(),
            path,
            sessionId,
            actorEmail.lowercase(),
            keyId,
            timestamp,
            nonce,
        ).joinToString("\n")
        DeviceProof(
            deviceKeyId = keyId,
            timestamp = timestamp,
            nonce = nonce,
            signature = sign(message),
            mlDsa65 = optional { key?.ticket(message) },
        )
    }

    suspend fun signWebSocketAuth(
        ticketId: String,
        sessionId: String,
        actorEmail: String,
        deviceKeyId: String,
        nonce: String,
    ): SocketProof = withContext(Dispatchers.IO) {
        val message = listOf(
            "SM-MOBILE-TERMINAL-WS-V1",
            ticketId,
            sessionId,
            actorEmail.lowercase(),
            deviceKeyId,
            nonce,
        ).joinToString("\n")
        SocketProof(
            signature = sign(message),
            mlDsa65Signature = optional { signingKey(deviceKeyId, create = false)?.sign(message) },
        )
    }

    private fun signingKey(id: String, create: Boolean): TerminalSigningKey? {
        val app = context ?: return null
        return optional { TerminalKeyStore.load(app.noBackupFilesDir, id, create) }
    }

    // Optional provider/storage failures never suppress the mandatory P-256
    // signature. Do not log key material or provider exception messages.
    private inline fun <T> optional(block: () -> T): T? {
        try {
            return block()
        } catch (cancel: CancellationException) {
            throw cancel
        } catch (_: Exception) {
            Log.w("MobileTerminal", "ML-DSA-65 observation unavailable")
        } catch (_: LinkageError) {
            Log.w("MobileTerminal", "ML-DSA-65 provider unavailable")
        }
        return null
    }

    private fun sign(message: String): String {
        val privateKey = ensurePrivateKey()
        val signer = Signature.getInstance("SHA256withECDSA")
        signer.initSign(privateKey)
        signer.update(message.toByteArray(Charsets.UTF_8))
        return Base64.encodeToString(signer.sign(), Base64.NO_WRAP)
    }

    private fun ensurePrivateKey(): PrivateKey {
        ensureKeyPair()
        return keyStore.getKey(KEY_ALIAS, null) as PrivateKey
    }

    private fun ensureKeyPair(): KeyStore.PrivateKeyEntry {
        keyStore.getEntry(KEY_ALIAS, null)?.let { entry ->
            if (entry is KeyStore.PrivateKeyEntry) {
                return entry
            }
        }
        val generator = KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_EC, ANDROID_KEYSTORE)
        val spec = KeyGenParameterSpec.Builder(
            KEY_ALIAS,
            KeyProperties.PURPOSE_SIGN or KeyProperties.PURPOSE_VERIFY,
        )
            .setAlgorithmParameterSpec(ECGenParameterSpec("secp256r1"))
            .setDigests(KeyProperties.DIGEST_SHA256)
            .setUserAuthenticationRequired(false)
            .build()
        generator.initialize(spec)
        generator.generateKeyPair()
        return keyStore.getEntry(KEY_ALIAS, null) as KeyStore.PrivateKeyEntry
    }

    private fun randomNonce(): String {
        val bytes = ByteArray(18)
        java.security.SecureRandom().nextBytes(bytes)
        return Base64.encodeToString(bytes, Base64.URL_SAFE or Base64.NO_WRAP or Base64.NO_PADDING)
    }

    private companion object {
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val KEY_ALIAS = "li.rajeshgo.sm.mobile_terminal_device_key.v1"
    }
}
