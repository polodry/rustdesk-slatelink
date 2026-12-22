package dev.slatelink.s9

internal object InputTiming {
    const val KEY_STEP_MS = 6L
    fun firstRetryMs(key: Boolean) = if (key) 2L else 4L
    fun secondRetryMs(key: Boolean) = if (key) 4L else 8L
}
