// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import java.io.File
import java.io.IOException
import java.security.CodeSigner
import java.security.MessageDigest
import java.util.jar.JarEntry
import java.util.jar.JarFile

/** A JAR whose signer identity is missing or ambiguous. */
class VerificationException(
    message: String,
) : Exception(message)

/** Verifies the signer identity of every entry in a JAR. */
object JarVerifier {
    private const val BUFFER_SIZE = 8192

    private val SIGNATURE_SUFFIXES = listOf(".SF", ".RSA", ".DSA", ".EC")

    private class SignerState {
        var total = 0
        var signed = 0
        val digests = LinkedHashSet<String>()
    }

    /** Returns one signer certificate digest, or an empty list for an unsigned JAR. */
    fun signerDigests(jarPath: String): List<String> {
        val file = File(jarPath)
        if (!file.isFile) {
            fail("JAR not found: $jarPath")
        }
        val state = SignerState()
        val archive =
            try {
                JarFile(file, true)
            } catch (error: IOException) {
                val detail = error.message?.takeIf(String::isNotBlank) ?: "the file could not be read"
                fail("cannot read JAR $jarPath: $detail")
            }
        archive.use { jar ->
            jar.stream().forEach { entry -> inspect(jar, entry, state) }
        }
        if (state.signed == 0) {
            return emptyList()
        }
        if (state.signed != state.total) {
            fail("JAR has unsigned entries")
        }
        if (state.digests.size != 1) {
            fail("JAR has ${state.digests.size} distinct signers")
        }
        return state.digests.toList()
    }

    private fun inspect(
        archive: JarFile,
        entry: JarEntry,
        state: SignerState,
    ) {
        if (entry.isDirectory || isSignatureMetadata(entry.name)) {
            return
        }
        state.total += 1
        read(archive, entry)
        val signers = entry.codeSigners
        if (signers.isNullOrEmpty()) {
            return
        }
        state.signed += 1
        state.digests.add(digestOf(entry, signers))
    }

    private fun read(
        archive: JarFile,
        entry: JarEntry,
    ) {
        try {
            // Reading to the end populates the entry signers; discard in
            // chunks so a large entry is never retained whole in memory.
            archive.getInputStream(entry).use { stream ->
                val buffer = ByteArray(BUFFER_SIZE)
                var read = stream.read(buffer)
                while (read >= 0) {
                    read = stream.read(buffer)
                }
            }
        } catch (error: SecurityException) {
            fail("JAR entry ${entry.name} failed verification: ${error.message.orEmpty()}")
        } catch (error: IOException) {
            fail("cannot read JAR entry ${entry.name}: ${error.message.orEmpty()}")
        }
    }

    private fun digestOf(
        entry: JarEntry,
        signers: Array<CodeSigner>,
    ): String {
        if (signers.size != 1) {
            fail("entry ${entry.name} has more than one signer")
        }
        val certificates = signers[0].signerCertPath.certificates
        if (certificates.isEmpty()) {
            fail("entry ${entry.name} has no signer certificate")
        }
        // One signer may present a chain; the leaf certificate is the pinned identity.
        return hex(MessageDigest.getInstance("SHA-256").digest(certificates[0].encoded))
    }

    private fun isSignatureMetadata(name: String): Boolean =
        name == "META-INF/MANIFEST.MF" ||
            (name.startsWith("META-INF/") && SIGNATURE_SUFFIXES.any(name::endsWith))

    private fun fail(message: String): Nothing = throw VerificationException(message)

    private fun hex(bytes: ByteArray): String = bytes.joinToString("") { "%02x".format(it) }
}
