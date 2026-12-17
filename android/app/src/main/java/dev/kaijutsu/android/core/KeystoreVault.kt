package dev.kaijutsu.android.core

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.io.File
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Encrypts the device's Ed25519 SSH private key at rest using an AES-256-GCM
 * key held inside Android Keystore (StrongBox / Titan M2 preferred on Pixel).
 *
 * The plaintext private key lives only in memory when handed to Rust's
 * `KeySource::from_openssh_str`.
 */
class KeystoreVault(private val context: Context) {
    private val keyAlias = "kaijutsu_device_ssh_wrap_v1"
    private val encFile = File(context.filesDir, "device_ed25519.enc")
    private val pubFile = File(context.filesDir, "device_ed25519.pub")
    private val fpFile = File(context.filesDir, "device_ed25519.fp")

    val knownHostsPath: String
        get() = File(context.filesDir, "known_hosts").absolutePath

    fun hasKeypair(): Boolean = encFile.exists() && pubFile.exists()

    fun publicKeyOpenssh(): String? = pubFile.takeIf { it.exists() }?.readText()?.trim()

    fun fingerprint(): String? = fpFile.takeIf { it.exists() }?.readText()?.trim()

    fun storeKeypair(material: KeypairMaterial) {
        val secretKey = getOrCreateWrapKey()
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, secretKey)
        val iv = cipher.iv
        val ciphertext = cipher.doFinal(material.privateKeyOpenssh.toByteArray(Charsets.UTF_8))

        // Format: [1 byte ivLen][iv][ciphertext]
        val packed = ByteArray(1 + iv.size + ciphertext.size)
        packed[0] = iv.size.toByte()
        System.arraycopy(iv, 0, packed, 1, iv.size)
        System.arraycopy(ciphertext, 0, packed, 1 + iv.size, ciphertext.size)

        atomicWriteBytes(encFile, packed)
        atomicWriteBytes(pubFile, material.publicKeyOpenssh.toByteArray(Charsets.UTF_8))
        atomicWriteBytes(fpFile, material.fingerprint.toByteArray(Charsets.UTF_8))
    }

    private fun atomicWriteBytes(target: File, data: ByteArray) {
        val tmp = File(target.parentFile, "${target.name}.tmp")
        tmp.writeBytes(data)
        if (!tmp.renameTo(target)) {
            target.writeBytes(data)
            tmp.delete()
        }
    }

    fun loadPrivateKeyOpenssh(): String? {
        if (!encFile.exists()) return null
        val packed = encFile.readBytes()
        if (packed.size < 2) return null
        val ivLen = packed[0].toInt() and 0xFF
        if (packed.size <= 1 + ivLen) return null
        val iv = packed.copyOfRange(1, 1 + ivLen)
        val ciphertext = packed.copyOfRange(1 + ivLen, packed.size)

        val secretKey = getOrCreateWrapKey()
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, secretKey, GCMParameterSpec(128, iv))
        val plaintext = cipher.doFinal(ciphertext)
        return String(plaintext, Charsets.UTF_8)
    }

    private fun getOrCreateWrapKey(): SecretKey {
        val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (ks.getKey(keyAlias, null) as? SecretKey)?.let { return it }

        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        val specBuilder = KeyGenParameterSpec.Builder(
            keyAlias,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)

        // Prefer StrongBox (Titan M2 on Pixel) when available; fall back cleanly to TEE.
        return try {
            specBuilder.setIsStrongBoxBacked(true)
            generator.init(specBuilder.build())
            generator.generateKey()
        } catch (_: Exception) {
            val teeSpec = KeyGenParameterSpec.Builder(
                keyAlias,
                KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
            )
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build()
            generator.init(teeSpec)
            generator.generateKey()
        }
    }
}
