// SPDX-License-Identifier: GPL-3.0-or-later

package android.preference

import android.content.Context
import android.content.InMemorySharedPreferences
import android.content.SharedPreferences
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.ConcurrentHashMap

/** Entry point extensions use to reach their settings stores. */
class PreferenceManager {
    companion object {
        private const val MAX_DIRECTORY_COMPONENT_BYTES = 255

        // 255-byte component limit minus ".properties.tmp-" plus a 36-character UUID,
        // the longest suffix a store file component carries when it is written.
        private const val MAX_FILE_COMPONENT_BYTES = 203
        private const val DIGEST_HEX_LENGTH = 64
        private const val DIGEST_MARKER = "~h"
        private const val BYTE_MASK = 0xff

        private val STORES = ConcurrentHashMap<String, SharedPreferences>()
        private val NAMESPACE = InheritableThreadLocal<String?>()

        /** Returns the default preferences for the context package. */
        @JvmStatic
        fun getDefaultSharedPreferences(context: Context): SharedPreferences = storeFor(context.getPackageName() + "_preferences")

        /** Returns the named preferences store, creating it on first use. */
        @JvmStatic
        fun getSharedPreferences(
            context: Context,
            name: String,
        ): SharedPreferences = storeFor(name)

        /** Returns the namespace thread local for coroutine propagation by the host. */
        fun namespaceLocal(): ThreadLocal<String?> = NAMESPACE

        /** Enters a namespace and returns the previous one. */
        fun enterNamespace(namespace: String?): String? {
            val previous = NAMESPACE.get()
            if (namespace.isNullOrBlank()) {
                NAMESPACE.remove()
            } else {
                NAMESPACE.set(namespace)
            }
            return previous
        }

        /** Restores a namespace returned by [enterNamespace]. */
        fun exitNamespace(previous: String?) {
            if (previous == null) {
                NAMESPACE.remove()
            } else {
                NAMESPACE.set(previous)
            }
        }

        /** Runs a block with stores namespaced by an extension package (its manifest package, or the JAR file name when the manifest declares none). */
        fun <T> withNamespace(
            namespace: String?,
            block: () -> T,
        ): T {
            val previous = enterNamespace(namespace)
            return try {
                block()
            } finally {
                exitNamespace(previous)
            }
        }

        private fun storeFor(name: String): SharedPreferences {
            val namespace = NAMESPACE.get()
            val effective = if (namespace.isNullOrBlank()) name else "$namespace/$name"
            return STORES.computeIfAbsent(effective) { InMemorySharedPreferences(storeFile(effective)) }
        }

        private fun storeFile(effective: String): File {
            val parts = effective.split('/')
            val directory =
                parts.dropLast(1).fold(preferencesRoot()) { parent, part ->
                    File(parent, sanitize(part, MAX_DIRECTORY_COMPONENT_BYTES))
                }
            return File(directory, sanitize(parts.last(), MAX_FILE_COMPONENT_BYTES) + ".properties")
        }

        private fun sanitize(
            part: String,
            maxBytes: Int,
        ): String {
            val encoded = encode(part)
            if (encoded.toByteArray(Charsets.UTF_8).size <= maxBytes) {
                return encoded
            }
            // The marker cannot appear in a plain part (never contains '~') or an
            // encoded part ('~' is only followed by four hex digits, and 'h' is not
            // one), so a truncated digest form stays distinct from every other name.
            // The digest covers the encoded form, whose bytes are lossless, unlike
            // the raw part's UTF-8 bytes (unpaired surrogates would collapse to '?').
            val prefixBudget = maxBytes - DIGEST_MARKER.length - DIGEST_HEX_LENGTH
            val digest =
                MessageDigest
                    .getInstance("SHA-256")
                    .digest(encoded.toByteArray(Charsets.UTF_8))
                    .joinToString("") { "%02x".format(it.toInt() and BYTE_MASK) }
            return truncateToByteBudget(encoded, prefixBudget) + DIGEST_MARKER + digest
        }

        private fun truncateToByteBudget(
            value: String,
            maxBytes: Int,
        ): String {
            var bytes = 0
            var end = 0
            while (end < value.length) {
                val width = Character.charCount(value.codePointAt(end))
                val codePointBytes = value.substring(end, end + width).toByteArray(Charsets.UTF_8).size
                if (bytes + codePointBytes > maxBytes) {
                    break
                }
                bytes += codePointBytes
                end += width
            }
            return value.substring(0, end)
        }

        private fun encode(part: String): String {
            // Dot-only parts would navigate as relative path components, so they skip the plain fast path.
            if (
                part.isNotEmpty() &&
                part.all { it.isLetterOrDigit() || it in "._-" } &&
                !part.all { it == '.' }
            ) {
                return part
            }
            // A plain part never contains '~', so escaping each unsafe char as
            // '~' plus its hex code keeps encoded parts distinct from plain ones.
            // Dots are encoded too so dot-only parts stay contained.
            return part
                .map { character ->
                    if (character.isLetterOrDigit() || character in "_-") {
                        character.toString()
                    } else {
                        "~" + "%04x".format(character.code)
                    }
                }.joinToString("")
                .ifBlank { "~" }
        }

        private fun preferencesRoot(): File {
            val configured =
                System.getProperty("zxcp.dataDir")?.takeIf(String::isNotBlank)
                    ?: System.getenv("ZXCP_DATA_DIR")?.takeIf(String::isNotBlank)
            return if (configured != null) {
                File(File(configured), "preferences")
            } else {
                val user =
                    (System.getProperty("user.name") ?: "user")
                        .replace('/', '_')
                        .replace('\\', '_')
                        .ifBlank { "user" }
                val userDirectory = File(System.getProperty("java.io.tmpdir"), user)
                File(userDirectory, "zxcp-preferences")
            }
        }
    }
}
