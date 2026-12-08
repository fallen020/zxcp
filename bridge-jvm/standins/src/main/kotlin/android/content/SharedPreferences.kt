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

    override fun getAll(): MutableMap<String, *> = values.toMutableMap()

    override fun getString(
        key: String,
        defValue: String?,
    ): String? = values[key] as? String ?: defValue

    override fun getStringSet(
        key: String,
        defValues: MutableSet<String>?,
    ): MutableSet<String>? {
        val stored = values[key] as? Set<*> ?: return defValues
        return stored.filterIsInstance<String>().toMutableSet()
    }

    override fun getInt(
        key: String,
        defValue: Int,
    ): Int = values[key] as? Int ?: defValue

    override fun getLong(
        key: String,
        defValue: Long,
    ): Long = values[key] as? Long ?: defValue

    override fun getFloat(
        key: String,
        defValue: Float,
    ): Float = values[key] as? Float ?: defValue

    override fun getBoolean(
        key: String,
        defValue: Boolean,
    ): Boolean = values[key] as? Boolean ?: defValue

    override fun contains(key: String): Boolean = values.containsKey(key)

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
        ): SharedPreferences.Editor = stage(key, values)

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
            clearAll = true
            removed.clear()
            staged.clear()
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
        }
    }
}
