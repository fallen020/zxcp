// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import java.io.InputStream
import java.io.OutputStream
import java.io.Writer
import java.util.concurrent.ConcurrentHashMap

/** Serves the strict JSON-RPC subset over newline-delimited JSON on stdio. */
class BridgeServer {
    private val json = Json
    private val dispatcher = RpcDispatcher()
    private val writerLock = Any()
    private val jobs = ConcurrentHashMap<Long, Job>()

    /** Reads requests until the stream ends. Diagnostics go to stderr, never to stdout. */
    fun serve(
        input: InputStream,
        output: OutputStream,
    ) = runBlocking(Dispatchers.Default) {
        val reader = input.bufferedReader()
        val writer = output.bufferedWriter()
        while (true) {
            val line = reader.readLine() ?: break
            when (val request = parse(line)) {
                is Parsed.Invalid -> {
                    respond(
                        writer,
                        errorFrame(
                            null,
                            RpcError.PARSE_ERROR,
                            "invalid JSON frame: ${request.reason}",
                        ),
                    )
                }

                is Parsed.Notification -> {
                    cancelIfRequested(request)
                }

                is Parsed.Request -> {
                    launchJob(writer, request)
                }
            }
        }
    }

    private fun parse(line: String): Parsed =
        if (line.isBlank()) {
            Parsed.Invalid("empty frame")
        } else {
            parseMessage(line)
        }

    private fun parseMessage(line: String): Parsed {
        val parsed = runCatching { json.parseToJsonElement(line) }
        val message = parsed.getOrNull()
        return when {
            message == null -> Parsed.Invalid(parsed.exceptionOrNull()?.message.orEmpty())
            message !is JsonObject -> Parsed.Invalid("frame is not a JSON object")
            else -> parseObject(message)
        }
    }

    private fun parseObject(message: JsonObject): Parsed {
        val method = (message["method"] as? JsonPrimitive)?.takeIf { it.isString }?.content
        val id = (message["id"] as? JsonPrimitive)?.content?.toLongOrNull()
        val params = message["params"] as? JsonObject
        return when {
            id == null -> Parsed.Notification(method, params)
            method == null -> Parsed.Invalid("request has no method")
            else -> Parsed.Request(id, method, params)
        }
    }

    private fun cancelIfRequested(notification: Parsed.Notification) {
        if (notification.method != CANCEL_METHOD) {
            return
        }
        val id =
            notification.params
                ?.get("id")
                ?.let { (it as? JsonPrimitive)?.content }
                ?.toLongOrNull()
                ?: return
        jobs.remove(id)?.cancel()
    }

    private fun CoroutineScope.launchJob(
        writer: Writer,
        request: Parsed.Request,
    ) {
        val job =
            launch {
                val outcome = runCatching { dispatcher.dispatch(request.method, request.params) }
                val failure = outcome.exceptionOrNull()
                when {
                    failure is CancellationException -> {
                        respond(
                            writer,
                            errorFrame(request.id, RpcError.CANCELLED, "Request cancelled"),
                        )
                    }

                    failure != null -> {
                        respond(
                            writer,
                            errorFrame(
                                request.id,
                                RpcError.REQUEST_ERROR,
                                failure.message?.takeIf(String::isNotBlank) ?: failure.javaClass.name,
                            ),
                        )
                    }

                    else -> {
                        respond(writer, resultFrame(request.id, outcome.getOrThrow()))
                    }
                }
            }
        jobs[request.id] = job
        job.invokeOnCompletion { jobs.remove(request.id) }
    }

    private fun resultFrame(
        id: Long,
        result: JsonElement,
    ): JsonObject =
        buildJsonObject {
            put("jsonrpc", JsonPrimitive("2.0"))
            put("id", JsonPrimitive(id))
            put("result", result)
        }

    private fun errorFrame(
        id: Long?,
        code: Int,
        message: String,
    ): JsonObject =
        buildJsonObject {
            put("jsonrpc", JsonPrimitive("2.0"))
            id?.let { put("id", JsonPrimitive(it)) }
            put(
                "error",
                buildJsonObject {
                    put("code", JsonPrimitive(code))
                    put("message", JsonPrimitive(message))
                },
            )
        }

    private fun respond(
        writer: Writer,
        frame: JsonObject,
    ) {
        synchronized(writerLock) {
            writer.write(frame.toString())
            writer.write("\n")
            writer.flush()
        }
    }

    private sealed interface Parsed {
        data class Invalid(
            val reason: String,
        ) : Parsed

        data class Notification(
            val method: String?,
            val params: JsonObject?,
        ) : Parsed

        data class Request(
            val id: Long,
            val method: String,
            val params: JsonObject?,
        ) : Parsed
    }

    private companion object {
        const val CANCEL_METHOD = "$/cancelRequest"
    }
}
