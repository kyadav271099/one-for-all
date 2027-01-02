package com.oneforall.oneforall

import java.util.concurrent.Executor
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.asExecutor

/**
 * Single shared bounded dispatcher/executor pool for the entire process.
 *
 * Keeps JVM/ART thread counts well under budget (< 55 total threads) and prevents ad-hoc
 * `Executors.new*` or unbounded `Dispatchers.IO` pools from starving Choreographer on Main.
 */
@OptIn(ExperimentalCoroutinesApi::class)
object AppExecutors {
  /** Shared bounded I/O dispatcher for settings, SQLite/JNI, cookie flushes, and network glue. */
  val ioDispatcher: CoroutineDispatcher = Dispatchers.IO.limitedParallelism(4)

  /** Shared bounded compute dispatcher for snapshot decoding, partitioning, and clipboard checks. */
  val computeDispatcher: CoroutineDispatcher = Dispatchers.Default.limitedParallelism(2)

  /** Shared bounded dispatcher strictly for small downsampled thumbnail/image fetches. */
  val thumbDispatcher: CoroutineDispatcher = Dispatchers.IO.limitedParallelism(2)

  /** Shared [Executor] facade backed by [ioDispatcher] (WebView startup & ProxyController). */
  val ioExecutor: Executor = ioDispatcher.asExecutor()
}
