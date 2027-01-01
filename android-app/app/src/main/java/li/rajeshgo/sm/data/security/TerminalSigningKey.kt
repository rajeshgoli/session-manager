package li.rajeshgo.sm.data.security

import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import java.io.File
import java.security.KeyFactory
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.MessageDigest
import java.security.Signature
import java.security.spec.PKCS8EncodedKeySpec
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import li.rajeshgo.sm.data.model.TerminalSignature
import org.bouncycastle.jcajce.interfaces.MLDSAPrivateKey
import org.bouncycastle.jce.provider.BouncyCastleProvider

// Software signing. Only the AES wrapping key lives in Android Keystore.
// Use a local provider instance so other algorithms (including TLS) are unaffected.
internal class TerminalSigningKey private constructor(private val key: MLDSAPrivateKey) {
    private val publicKey = key.publicKey.encoded

    // Both signatures cover the original V1 text. The nonce retains all its
    // randomness and binds the submitted public key to the enrolled P-256 key.
    fun bind(random: String): String {
        val hash = MessageDigest.getInstance("SHA-256").digest(publicKey)
        return random + "." + Base64.getUrlEncoder().withoutPadding().encodeToString(hash)
    }

    fun ticket(message: String) = TerminalSignature(
        publicKey = Base64.getEncoder().encodeToString(publicKey),
        signature = sign(message),
    )

    fun sign(message: String): String {
        val signer = Signature.getInstance(ALGORITHM, provider)
        signer.initSign(key)
        signer.update(message.toByteArray(Charsets.UTF_8))
        return Base64.getEncoder().encodeToString(signer.sign())
    }

    fun seal(wrapping: SecretKey, deviceKeyId: String): ByteArray {
        val cipher = Cipher.getInstance(CIPHER)
        cipher.init(Cipher.ENCRYPT_MODE, wrapping)
        check(cipher.iv.size == IV_SIZE)
        cipher.updateAAD(binding(deviceKeyId))
        val encoded = key.encoded
        return try {
            cipher.iv + cipher.doFinal(encoded)
        } finally {
            encoded.fill(0)
        }
    }

    companion object {
        private const val ALGORITHM = "ML-DSA-65"
        private const val CIPHER = "AES/GCM/NoPadding"
        private const val IV_SIZE = 12
        private val provider by lazy { BouncyCastleProvider() }

        private fun binding(id: String) = "SM-MOBILE-TERMINAL-ML-DSA-65-V1\n$id".toByteArray(Charsets.UTF_8)

        fun generate(): TerminalSigningKey {
            val pair = KeyPairGenerator.getInstance(ALGORITHM, provider).generateKeyPair()
            return TerminalSigningKey(pair.private as MLDSAPrivateKey)
        }

        fun open(wrapping: SecretKey, deviceKeyId: String, sealed: ByteArray): TerminalSigningKey {
            require(sealed.size > IV_SIZE + 16)
            val cipher = Cipher.getInstance(CIPHER)
            cipher.init(Cipher.DECRYPT_MODE, wrapping, GCMParameterSpec(128, sealed, 0, IV_SIZE))
            cipher.updateAAD(binding(deviceKeyId))
            val encoded = cipher.doFinal(sealed, IV_SIZE, sealed.size - IV_SIZE)
            return try {
                val factory = KeyFactory.getInstance(ALGORITHM, provider)
                TerminalSigningKey(factory.generatePrivate(PKCS8EncodedKeySpec(encoded)) as MLDSAPrivateKey)
            } finally {
                encoded.fill(0)
            }
        }
    }
}

internal object TerminalKeyStore {
    private const val ALIAS = "li.rajeshgo.sm.terminal_ml_dsa_65_wrap.v1"
    private const val FILE = "terminal_ml_dsa_65.v1"

    // Serialize concurrent attaches. Only provision on the first ticket, when
    // both halves are absent. Loss or corruption requires explicit recovery.
    @Synchronized
    fun load(directory: File, deviceKeyId: String, create: Boolean): TerminalSigningKey? {
        val file = AtomicFile(File(directory, FILE))
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        if (file.baseFile.exists() || store.containsAlias(ALIAS)) {
            check(file.baseFile.length() in 1L..16_384L)
            val wrapping = store.getKey(ALIAS, null) as SecretKey
            return TerminalSigningKey.open(wrapping, deviceKeyId, file.readFully())
        }
        if (!create) return null
        val key = TerminalSigningKey.generate()
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        generator.init(
            KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setKeySize(256)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .build(),
        )
        val wrapping = generator.generateKey()
        val encrypted = key.seal(wrapping, deviceKeyId)
        val output = file.startWrite()
        try {
            output.write(encrypted)
            file.finishWrite(output)
        } catch (error: Exception) {
            file.failWrite(output)
            throw error
        }
        // Do not advertise a key until it can be recovered from disk.
        return TerminalSigningKey.open(wrapping, deviceKeyId, file.readFully())
    }
}
