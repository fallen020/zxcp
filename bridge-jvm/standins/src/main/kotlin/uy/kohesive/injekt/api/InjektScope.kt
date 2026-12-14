// SPDX-License-Identifier: GPL-3.0-or-later

package uy.kohesive.injekt.api

import java.lang.reflect.Type
import java.util.concurrent.ConcurrentHashMap

/** Minimal service registry holding one singleton instance per type. */
class InjektScope : InjektFactory {
    private val singletons = ConcurrentHashMap<Type, Any>()

    /** Registers one singleton instance for the referenced type. */
    fun <T> addSingleton(
        reference: TypeReference<T>,
        instance: T,
    ) {
        singletons[reference.type] = instance as Any
    }

    /** Returns the registered instance for a type. */
    @Suppress("UNCHECKED_CAST") // the registry only stores values under their registered type
    override fun <R> getInstance(type: Type): R {
        val found = singletons[type] ?: throw IllegalStateException("no instance registered for $type")
        return found as R
    }

    /** Returns the registered instance for a type, or nothing when absent. */
    @Suppress("UNCHECKED_CAST") // the registry only stores values under their registered type
    fun <R> getInstanceOrNull(type: Type): R? = singletons[type] as? R
}
