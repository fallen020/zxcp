// SPDX-License-Identifier: GPL-3.0-or-later

package android.content

import java.util.concurrent.ConcurrentHashMap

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

/** Thread-safe in-memory [SharedPreferences] used by the stand-ins. */
class InMemorySharedPreferences : SharedPreferences {
    private val values = ConcurrentHashMap<String, Any>()

    override fun getAll(): MutableMap<String, *> = synchronized(values) { values.toMutableMap() }

    // Every read takes the same monitor the editor flush applies under, so
    // one applied edit is never observed half-applied through any getter.
    override fun getString(
        key: String,
        defValue: String?,
    ): String? = synchronized(values) { values[key] as? String ?: defValue }

    override fun getStringSet(
        key: String,
        defValues: MutableSet<String>?,
    ): MutableSet<String>? =
        synchronized(values) {
            val stored = values[key] as? Set<*> ?: return defValues
            stored.filterIsInstance<String>().toMutableSet()
        }

    override fun getInt(
        key: String,
        defValue: Int,
    ): Int = synchronized(values) { values[key] as? Int ?: defValue }

    override fun getLong(
        key: String,
        defValue: Long,
    ): Long = synchronized(values) { values[key] as? Long ?: defValue }

    override fun getFloat(
        key: String,
        defValue: Float,
    ): Float = synchronized(values) { values[key] as? Float ?: defValue }

    override fun getBoolean(
        key: String,
        defValue: Boolean,
    ): Boolean = synchronized(values) { values[key] as? Boolean ?: defValue }

    override fun contains(key: String): Boolean = synchronized(values) { values.containsKey(key) }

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

        override fun commit(): Boolean {
            flush()
            return true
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
                if (clearAll) {
                    values.clear()
                }
                values.keys.removeAll(removed)
                for ((key, value) in staged) {
                    if (value == null) {
                        values.remove(key)
                    } else {
                        values[key] = value
                    }
                }
                staged.clear()
                removed.clear()
                clearAll = false
            }
        }
    }
}
