package dev.slatelink.s9

import android.view.KeyEvent

/**
 * Android KEYCODE_* -> Linux KEY_* codes (used for on-screen keyboards / virtual devices;
 * physical keyboards use the exact evdev scan code instead), plus US-layout character typing.
 */
object KeyMaps {
    const val KEY_LEFTSHIFT = 42

    private val androidToLinuxMap: Map<Int, Int> = buildMap {
        // Letters
        val letters = intArrayOf(30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44)
        for (i in 0 until 26) put(KeyEvent.KEYCODE_A + i, letters[i])
        // Digits row: KEY_1..KEY_9 = 2..10, KEY_0 = 11
        for (i in 1..9) put(KeyEvent.KEYCODE_0 + i, 1 + i)
        put(KeyEvent.KEYCODE_0, 11)
        // F-keys: F1..F10 = 59..68, F11 = 87, F12 = 88
        for (i in 0 until 10) put(KeyEvent.KEYCODE_F1 + i, 59 + i)
        put(KeyEvent.KEYCODE_F11, 87); put(KeyEvent.KEYCODE_F12, 88)
        put(KeyEvent.KEYCODE_ESCAPE, 1)
        put(KeyEvent.KEYCODE_MINUS, 12); put(KeyEvent.KEYCODE_EQUALS, 13)
        put(KeyEvent.KEYCODE_DEL, 14); put(KeyEvent.KEYCODE_TAB, 15)
        put(KeyEvent.KEYCODE_LEFT_BRACKET, 26); put(KeyEvent.KEYCODE_RIGHT_BRACKET, 27)
        put(KeyEvent.KEYCODE_ENTER, 28); put(KeyEvent.KEYCODE_CTRL_LEFT, 29)
        put(KeyEvent.KEYCODE_SEMICOLON, 39); put(KeyEvent.KEYCODE_APOSTROPHE, 40)
        put(KeyEvent.KEYCODE_GRAVE, 41); put(KeyEvent.KEYCODE_SHIFT_LEFT, 42)
        put(KeyEvent.KEYCODE_BACKSLASH, 43); put(KeyEvent.KEYCODE_COMMA, 51)
        put(KeyEvent.KEYCODE_PERIOD, 52); put(KeyEvent.KEYCODE_SLASH, 53)
        put(KeyEvent.KEYCODE_SHIFT_RIGHT, 54); put(KeyEvent.KEYCODE_NUMPAD_MULTIPLY, 55)
        put(KeyEvent.KEYCODE_ALT_LEFT, 56); put(KeyEvent.KEYCODE_SPACE, 57)
        put(KeyEvent.KEYCODE_CAPS_LOCK, 58); put(KeyEvent.KEYCODE_NUM_LOCK, 69)
        put(KeyEvent.KEYCODE_SCROLL_LOCK, 70)
        put(KeyEvent.KEYCODE_NUMPAD_7, 71); put(KeyEvent.KEYCODE_NUMPAD_8, 72); put(KeyEvent.KEYCODE_NUMPAD_9, 73)
        put(KeyEvent.KEYCODE_NUMPAD_SUBTRACT, 74)
        put(KeyEvent.KEYCODE_NUMPAD_4, 75); put(KeyEvent.KEYCODE_NUMPAD_5, 76); put(KeyEvent.KEYCODE_NUMPAD_6, 77)
        put(KeyEvent.KEYCODE_NUMPAD_ADD, 78)
        put(KeyEvent.KEYCODE_NUMPAD_1, 79); put(KeyEvent.KEYCODE_NUMPAD_2, 80); put(KeyEvent.KEYCODE_NUMPAD_3, 81)
        put(KeyEvent.KEYCODE_NUMPAD_0, 82); put(KeyEvent.KEYCODE_NUMPAD_DOT, 83)
        put(KeyEvent.KEYCODE_NUMPAD_ENTER, 96); put(KeyEvent.KEYCODE_CTRL_RIGHT, 97)
        put(KeyEvent.KEYCODE_NUMPAD_DIVIDE, 98); put(KeyEvent.KEYCODE_SYSRQ, 99)
        put(KeyEvent.KEYCODE_ALT_RIGHT, 100)
        put(KeyEvent.KEYCODE_MOVE_HOME, 102); put(KeyEvent.KEYCODE_DPAD_UP, 103)
        put(KeyEvent.KEYCODE_PAGE_UP, 104); put(KeyEvent.KEYCODE_DPAD_LEFT, 105)
        put(KeyEvent.KEYCODE_DPAD_RIGHT, 106); put(KeyEvent.KEYCODE_MOVE_END, 107)
        put(KeyEvent.KEYCODE_DPAD_DOWN, 108); put(KeyEvent.KEYCODE_PAGE_DOWN, 109)
        put(KeyEvent.KEYCODE_INSERT, 110); put(KeyEvent.KEYCODE_FORWARD_DEL, 111)
        put(KeyEvent.KEYCODE_VOLUME_MUTE, 113); put(KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, 164)
        put(KeyEvent.KEYCODE_MEDIA_NEXT, 163); put(KeyEvent.KEYCODE_MEDIA_PREVIOUS, 165)
        put(KeyEvent.KEYCODE_BREAK, 119)
        put(KeyEvent.KEYCODE_META_LEFT, 125); put(KeyEvent.KEYCODE_META_RIGHT, 126)
        put(KeyEvent.KEYCODE_MENU, 139)
    }

    fun androidToLinux(keyCode: Int): Int = androidToLinuxMap[keyCode] ?: 0

    // US layout: unshifted and shifted characters for each key.
    private val charMap: Map<Char, Pair<Int, Boolean>> = buildMap {
        val rows = listOf(
            "`1234567890-=" to intArrayOf(41, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13),
            "~!@#$%^&*()_+" to intArrayOf(41, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13),
            "qwertyuiop[]\\" to intArrayOf(16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 43),
            "QWERTYUIOP{}|" to intArrayOf(16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 43),
            "asdfghjkl;'" to intArrayOf(30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40),
            "ASDFGHJKL:\"" to intArrayOf(30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40),
            "zxcvbnm,./" to intArrayOf(44, 45, 46, 47, 48, 49, 50, 51, 52, 53),
            "ZXCVBNM<>?" to intArrayOf(44, 45, 46, 47, 48, 49, 50, 51, 52, 53),
        )
        rows.forEachIndexed { idx, (chars, codes) ->
            val shifted = idx % 2 == 1
            chars.forEachIndexed { i, c -> put(c, codes[i] to shifted) }
        }
        put(' ', 57 to false); put('\n', 28 to false); put('\t', 15 to false)
    }

    fun charToKey(c: Char): Pair<Int, Boolean>? = charMap[c]

    /** Text as US-keyboard characters: typographic quotes, dashes, ellipses, non-breaking
     *  spaces and CRLF (common in copied text) become their ASCII forms instead of vanishing. */
    fun plainText(text: CharSequence): String {
        val out = StringBuilder(text.length)
        var i = 0
        while (i < text.length) {
            val c = text[i]
            when (c) {
                '\u2018', '\u2019', '\u201A', '\u2032', '\u00B4' -> out.append('\'')
                '\u201C', '\u201D', '\u201E', '\u2033', '\u00AB', '\u00BB' -> out.append('"')
                '\u2010', '\u2011', '\u2012', '\u2013', '\u2014', '\u2015', '\u2212' -> out.append('-')
                '\u2026' -> out.append("...")
                '\u00A0', '\u2002', '\u2003', '\u2009', '\u202F', '\u3000' -> out.append(' ')
                '\u2022' -> out.append('*')
                '\r' -> if (i + 1 >= text.length || text[i + 1] != '\n') out.append('\n')
                else -> out.append(c)
            }
            i++
        }
        return out.toString()
    }
}
