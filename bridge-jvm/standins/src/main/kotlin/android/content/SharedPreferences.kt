// SPDX-License-Identifier: GPL-3.0-or-later

package android.content

import java.io.File
import java.io.IOException
import java.io.RandomAccessFile
import java.nio.channels.OverlappingFileLockException
import java.nio.file.AtomicMoveNotSupportedException
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.nio.file.attribute.BasicFileAttributes
import java.nio.file.attribute.FileTime
import java.nio.file.attribute.PosixFilePermissions
import java.util.Properties
import java.util.UUID
import java.util.concurrent.CancellationException
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.locks.LockSupport

/** Key-value settings store extensions read their defaults from. */
interface SharedPreferences {
    /** Returns every stored value. */
    fun getAll(): MutableMap<String, *>

    /** Returns the string stored under the key, or the default when absent. */
    fun getString(
        key: String,
        defValue: String?,
    ): String?

    /** Returns the string set stored under the key, or the default when absent. */
    fun getStringSet(
        key: String,
        defValues: MutableSet<String>?,
    ): MutableSet<String>?

    /** Returns the integer stored under the key, or the default when absent. */
    fun getInt(
        key: String,
        defValue: Int,
    ): Int

    /** Returns the long stored under the key, or the default when absent. */
    fun getLong(
        key: String,
        defValue: Long,
    ): Long

    /** Returns the float stored under the key, or the default when absent. */
    fun getFloat(
        key: String,
        defValue: Float,
    ): Float

    /** Returns the boolean stored under the key, or the default when absent. */
    fun getBoolean(
        key: String,
        defValue: Boolean,
    ): Boolean

    /** Returns whether the key has a stored value. */
    fun contains(key: String): Boolean

    /** Returns an editor that stages changes for this store. */
    fun edit(): Editor

    /** Stages changes to a [SharedPreferences] store. */
    interface Editor {
        /** Stages a string value. */
        fun putString(
            key: String,
            value: String?,
        ): Editor

        /** Stages a string set value. */
        fun putStringSet(
            key: String,
            values: MutableSet<String>?,
        ): Editor

        /** Stages an integer value. */
        fun putInt(
            key: String,
            value: Int,
        ): Editor

        /** Stages a long value. */
        fun putLong(
            key: String,
            value: Long,
        ): Editor

        /** Stages a float value. */
        fun putFloat(
            key: String,
            value: Float,
        ): Editor

        /** Stages a boolean value. */
        fun putBoolean(
            key: String,
            value: Boolean,
        ): Editor

        /** Stages the removal of a key. */
        fun remove(key: String): Editor

        /** Stages the removal of every key. */
        fun clear(): Editor

        /** Applies the staged changes. */
        fun apply()

        /** Applies the staged changes and reports success. */
        fun commit(): Boolean
    }
}

/** Thread-safe preferences, optionally backed by one file on disk. */
class InMemorySharedPreferences(
    private val backingFile: File? = null,
) : SharedPreferences {
    private val values = ConcurrentHashMap<String, Any>()
    private var loadedStamp: Pair<FileTime, Long>? = null

    init {
        backingFile?.let { file ->
            loadedStamp = fileStamp(file)
            loadFrom(file, values)
        }
    }

    override fun getAll(): MutableMap<String, *> =
        synchronized(values) {
            refreshFromFileIfChanged()
            values.toMutableMap()
        }

    // Every read takes the same monitor the editor flush applies under, so
    // one applied edit is never observed half-applied through any getter.
    override fun getString(
        key: String,
        defValue: String?,
    ): String? =
        synchronized(values) {
            refreshFromFileIfChanged()
            val stored = values[key] ?: return defValue
            stored as? String ?: throw ClassCastException("preference $key does not hold a String")
        }

    override fun getStringSet(
        key: String,
        defValues: MutableSet<String>?,
    ): MutableSet<String>? =
        synchronized(values) {
            refreshFromFileIfChanged()
            val stored = values[key] ?: return defValues
            val set =
                stored as? Set<*> ?: throw ClassCastException("preference $key does not hold a string set")
            set.filterIsInstance<String>().toMutableSet()
        }

    override fun getInt(
        key: String,
        defValue: Int,
    ): Int =
        synchronized(values) {
            refreshFromFileIfChanged()
            val stored = values[key] ?: return defValue
            stored as? Int ?: throw ClassCastException("preference $key does not hold a Int")
        }

    override fun getLong(
        key: String,
        defValue: Long,
    ): Long =
        synchronized(values) {
            refreshFromFileIfChanged()
            val stored = values[key] ?: return defValue
            stored as? Long ?: throw ClassCastException("preference $key does not hold a Long")
        }

    override fun getFloat(
        key: String,
        defValue: Float,
    ): Float =
        synchronized(values) {
            refreshFromFileIfChanged()
            val stored = values[key] ?: return defValue
            stored as? Float ?: throw ClassCastException("preference $key does not hold a Float")
        }

    override fun getBoolean(
        key: String,
        defValue: Boolean,
    ): Boolean =
        synchronized(values) {
            refreshFromFileIfChanged()
            val stored = values[key] ?: return defValue
            stored as? Boolean ?: throw ClassCastException("preference $key does not hold a Boolean")
        }

    override fun contains(key: String): Boolean =
        synchronized(values) {
            refreshFromFileIfChanged()
            values.containsKey(key)
        }

    override fun edit(): SharedPreferences.Editor = EditorImpl()

    private inner class EditorImpl : SharedPreferences.Editor {
        private val staged = mutableMapOf<String, Any?>()
        private val removed = mutableSetOf<String>()
        private var clearAll = false

        override fun putString(
            key: String,
            value: String?,
        ): SharedPreferences.Editor = stage(key, value)

        override fun putStringSet(
            key: String,
            values: MutableSet<String>?,
        ): SharedPreferences.Editor = stage(key, values?.let { HashSet(it) })

        override fun putInt(
            key: String,
            value: Int,
        ): SharedPreferences.Editor = stage(key, value)

        override fun putLong(
            key: String,
            value: Long,
        ): SharedPreferences.Editor = stage(key, value)

        override fun putFloat(
            key: String,
            value: Float,
        ): SharedPreferences.Editor = stage(key, value)

        override fun putBoolean(
            key: String,
            value: Boolean,
        ): SharedPreferences.Editor = stage(key, value)

        override fun remove(key: String): SharedPreferences.Editor {
            removed.add(key)
            staged.remove(key)
            return this
        }

        override fun clear(): SharedPreferences.Editor {
            // Clearing the store at flush time must not discard puts staged
            // before the clear; they apply after the clear, as on Android.
            clearAll = true
            return this
        }

        override fun apply() {
            flush()
        }

        override fun commit(): Boolean =
            try {
                flush()
                true
            } catch (_: IllegalStateException) {
                false
            }

        private fun stage(
            key: String,
            value: Any?,
        ): SharedPreferences.Editor {
            removed.remove(key)
            staged[key] = value
            return this
        }

        private fun flush() {
            synchronized(values) {
                withStoreLock {
                    val merged = LinkedHashMap<String, Any>()
                    val file = backingFile
                    if (file != null) {
                        loadFrom(file, merged)
                    } else {
                        merged.putAll(values)
                    }
                    if (clearAll) {
                        merged.clear()
                    }
                    merged.keys.removeAll(removed)
                    for ((key, value) in staged) {
                        if (value == null) {
                            merged.remove(key)
                        } else {
                            merged[key] = value
                        }
                    }
                    persistLocked(merged)
                    values.clear()
                    values.putAll(merged)
                    loadedStamp = fileStamp(file)
                }
                staged.clear()
                removed.clear()
                clearAll = false
            }
        }
    }

    // Caller holds the values monitor, matching the editor flush lock order.
    // A malformed replacement keeps the last-good values: its stamp is
    // acknowledged so reads serve the cache until the stamp changes, then
    // the reload is retried.
    private fun refreshFromFileIfChanged() {
        val file = backingFile ?: return
        if (fileStamp(file) == loadedStamp) {
            return
        }
        withStoreLock {
            val stamp = fileStamp(file)
            if (stamp == loadedStamp) {
                return@withStoreLock
            }
            val reloaded = LinkedHashMap<String, Any>()
            try {
                loadFrom(file, reloaded)
            } catch (_: IllegalStateException) {
                loadedStamp = stamp
                return@withStoreLock
            }
            values.clear()
            values.putAll(reloaded)
            loadedStamp = stamp
        }
    }

    private fun fileStamp(file: File?): Pair<FileTime, Long>? {
        if (file == null || !file.isFile) {
            return null
        }
        return try {
            val attributes = Files.readAttributes(file.toPath(), BasicFileAttributes::class.java)
            attributes.lastModifiedTime() to attributes.size()
        } catch (_: IOException) {
            null
        }
    }

    private fun loadFrom(
        file: File,
        target: MutableMap<String, Any>,
    ) {
        if (!file.isFile) {
            return
        }
        val properties = Properties()
        try {
            file.inputStream().use { properties.load(it) }
        } catch (error: IOException) {
            throw IllegalStateException("cannot read preferences file ${file.path}: ${error.message}", error)
        } catch (error: IllegalArgumentException) {
            throw IllegalStateException("cannot read preferences file ${file.path}: ${error.message}", error)
        }
        for (name in properties.stringPropertyNames()) {
            val raw = properties.getProperty(name) ?: continue
            target[name] = decodePreference(raw, file)
        }
    }

    private fun persistLocked(snapshot: Map<String, Any>) {
        val file = backingFile ?: return
        val properties = Properties()
        for ((key, value) in snapshot) {
            properties.setProperty(key, encodePreference(value))
        }
        val directory = file.parentFile ?: File(".")
        directory.mkdirs()
        val temporary = File(directory, file.name + ".tmp-" + UUID.randomUUID().toString())
        try {
            createPrivateTempFile(temporary)
            Files.newOutputStream(temporary.toPath()).use { properties.store(it, null) }
            moveIntoPlace(temporary, file)
        } catch (error: IOException) {
            temporary.delete()
            throw IllegalStateException("cannot write preferences file ${file.path}: ${error.message}", error)
        }
    }

    private fun withStoreLock(block: () -> Unit) {
        checkNotInterrupted()
        val file = backingFile
        if (file == null) {
            block()
            return
        }
        val directory = file.parentFile ?: File(".")
        directory.mkdirs()
        val lockFile = File(directory, file.name + ".lock")
        try {
            RandomAccessFile(lockFile, "rw").use { access ->
                val channel = access.channel
                val deadline = System.currentTimeMillis() + LOCK_WAIT_MS
                while (true) {
                    val lock =
                        try {
                            channel.tryLock()
                        } catch (_: OverlappingFileLockException) {
                            null
                        }
                    if (lock != null) {
                        try {
                            checkNotInterrupted()
                            block()
                        } finally {
                            lock.release()
                        }
                        return
                    }
                    checkNotInterrupted()
                    if (System.currentTimeMillis() >= deadline) {
                        throw IllegalStateException("cannot lock preferences file ${file.path}")
                    }
                    LockSupport.parkNanos(LOCK_POLL_NS)
                }
            }
        } catch (error: IOException) {
            throw IllegalStateException("cannot lock preferences file ${file.path}: ${error.message}", error)
        }
    }

    private fun checkNotInterrupted() {
        if (Thread.currentThread().isInterrupted) {
            throw CancellationException("preference write cancelled")
        }
    }

    private companion object {
        const val LOCK_WAIT_MS = 10_000L
        const val LOCK_POLL_NS = 10_000_000L
    }

    private fun createPrivateTempFile(temporary: File) {
        val path = temporary.toPath()
        if (path.fileSystem.supportedFileAttributeViews().contains("posix")) {
            val permissions = PosixFilePermissions.fromString("rw-------")
            Files.createFile(path, PosixFilePermissions.asFileAttribute(permissions))
        } else {
            Files.createFile(path)
        }
    }

    private fun moveIntoPlace(
        temporary: File,
        target: File,
    ) {
        try {
            Files.move(
                temporary.toPath(),
                target.toPath(),
                StandardCopyOption.ATOMIC_MOVE,
                StandardCopyOption.REPLACE_EXISTING,
            )
        } catch (_: AtomicMoveNotSupportedException) {
            Files.move(temporary.toPath(), target.toPath(), StandardCopyOption.REPLACE_EXISTING)
        }
    }
}

private fun encodePreference(value: Any): String =
    when (value) {
        is String -> "S:$value"
        is Int -> "I:$value"
        is Long -> "L:$value"
        is Float -> "F:$value"
        is Boolean -> "B:$value"
        is Set<*> -> "SS:" + value.filterIsInstance<String>().joinToString("") { "${it.length}:$it" }
        else -> "S:$value"
    }

private fun decodePreference(
    raw: String,
    file: File,
): Any {
    val tag = raw.substringBefore(':')
    val payload = raw.substringAfter(':', "")

    fun fail(reason: String): Nothing = throw IllegalStateException("cannot read preferences file ${file.path}: $reason")
    return try {
        when (tag) {
            "S" -> payload
            "I" -> payload.toInt()
            "L" -> payload.toLong()
            "F" -> payload.toFloat()
            "B" -> payload.toBooleanStrict()
            "SS" -> decodeStringSet(payload, file)
            else -> fail("unsupported entry type $tag")
        }
    } catch (error: IllegalStateException) {
        throw error
    } catch (_: IllegalArgumentException) {
        fail("malformed entry")
    } catch (_: IndexOutOfBoundsException) {
        fail("malformed entry")
    }
}

private fun decodeStringSet(
    payload: String,
    file: File,
): MutableSet<String> {
    val result = mutableSetOf<String>()
    var index = 0
    while (index < payload.length) {
        val separator = payload.indexOf(':', index)
        if (separator < 0) {
            throw IllegalStateException("cannot read preferences file ${file.path}: malformed string set")
        }
        val length =
            payload.substring(index, separator).toIntOrNull()
                ?: throw IllegalStateException("cannot read preferences file ${file.path}: malformed string set")
        val start = separator + 1
        result.add(payload.substring(start, start + length))
        index = start + length
    }
    return result
}
