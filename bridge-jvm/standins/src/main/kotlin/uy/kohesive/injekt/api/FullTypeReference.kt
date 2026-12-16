// SPDX-License-Identifier: GPL-3.0-or-later

package uy.kohesive.injekt.api

import java.lang.reflect.ParameterizedType
import java.lang.reflect.Type

/** A type reference that captures its type argument from the subclass declaration. */
abstract class FullTypeReference<T> : TypeReference<T> {
    /** The reflected type argument captured from the subclass. */
    override val type: Type
        get() {
            val parameterized =
                javaClass.genericSuperclass as? ParameterizedType
                    ?: error(
                        "FullTypeReference must extend a parameterized type, " +
                            "got ${javaClass.genericSuperclass}",
                    )
            return parameterized.actualTypeArguments[0]
        }
}
