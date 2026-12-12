// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.network

import kotlinx.coroutines.suspendCancellableCoroutine
import okhttp3.Call
import okhttp3.Callback
import okhttp3.Response
import rx.Observable
import java.io.IOException
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

/** Emits the response of a call on subscription, cloning the call per subscriber. */
fun Call.asObservable(): Observable<Response> =
    Observable.create(
        { emitter ->
            val call = clone()
            val cancelled =
                java.util.concurrent.atomic
                    .AtomicBoolean(false)
            emitter.setCancellation {
                cancelled.set(true)
                call.cancel()
            }
            try {
                val response = call.execute()
                if (!cancelled.get()) {
                    emitter.onNext(response)
                    emitter.onCompleted()
                }
            } catch (error: Exception) {
                if (!cancelled.get()) {
                    emitter.onError(error)
                }
            }
        },
        rx.Emitter.BackpressureMode.LATEST,
    )

/** Emits a successful response, or fails with the HTTP status code. */
fun Call.asObservableSuccess(): Observable<Response> =
    asObservable().doOnNext { response ->
        if (!response.isSuccessful) {
            response.close()
            throw HttpException(response.code)
        }
    }

/** Awaits the response of a call, cancelling the call when the waiter goes away. */
suspend fun Call.await(): Response =
    suspendCancellableCoroutine { continuation ->
        continuation.invokeOnCancellation { cancel() }
        enqueue(
            object : Callback {
                override fun onFailure(
                    call: Call,
                    e: IOException,
                ) {
                    if (continuation.isActive) {
                        continuation.resumeWithException(e)
                    }
                }

                override fun onResponse(
                    call: Call,
                    response: Response,
                ) {
                    if (continuation.isActive) {
                        continuation.resume(response)
                    } else {
                        response.close()
                    }
                }
            },
        )
    }

/** Awaits a successful response, or fails with the HTTP status code. */
suspend fun Call.awaitSuccess(): Response {
    val response = await()
    if (!response.isSuccessful) {
        response.close()
        throw HttpException(response.code)
    }
    return response
}
