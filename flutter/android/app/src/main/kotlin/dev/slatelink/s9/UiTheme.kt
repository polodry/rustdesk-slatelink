package dev.slatelink.s9

import android.content.Context
import android.content.res.ColorStateList
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.view.Gravity
import android.view.View
import android.widget.LinearLayout
import android.widget.TextView
import androidx.appcompat.widget.SwitchCompat

/**
 * Shared dark-glass OLED styling for the tablet UI (Galaxy Tab S9 landscape, Android 13–16).
 * Pure lightweight Android drawables — no extra dependencies and zero runtime cost while streaming.
 */
internal object UiTheme {
    // Surfaces
    const val SURFACE_GLASS = 0xDC0F172A.toInt()       // floating pill / FAB
    const val SURFACE_CARD = 0xF2111827.toInt()        // centered state / unlock / modal sheet
    const val SURFACE_SECTION = 0xFF172033.toInt()     // grouped settings section
    const val SURFACE_INPUT = 0xFF0C1322.toInt()       // text inputs / segmented track
    const val SURFACE_KEYBAR = 0xF20B1120.toInt()      // extended key bar dock
    const val SURFACE_KEY = 0xFF1E293B.toInt()         // keycap default
    const val SURFACE_KEY_ALT = 0xFF283548.toInt()     // action keycap (close / abc)

    // Borders & dividers
    const val BORDER_SUBTLE = 0x3394A3B8.toInt()
    const val BORDER_STRONG = 0x4D94A3B8.toInt()
    const val DIVIDER = 0x2294A3B8.toInt()

    // Text
    const val TEXT_PRIMARY = 0xFFF8FAFC.toInt()
    const val TEXT_SECONDARY = 0xFF94A3B8.toInt()
    const val TEXT_MUTED = 0xFF64748B.toInt()

    // Accents & status
    const val ACCENT = 0xFF3B82F6.toInt()
    const val ACCENT_BORDER = 0xFF60A5FA.toInt()
    const val ACCENT_SOFT = 0x2E3B82F6.toInt()
    const val STATUS_OK = 0xFF22C55E.toInt()
    const val STATUS_WARN = 0xFFF59E0B.toInt()
    const val STATUS_ERR = 0xFFEF4444.toInt()
    const val DANGER_BG = 0x24EF4444.toInt()
    const val DANGER_BORDER = 0x66EF4444.toInt()
    const val DANGER_TEXT = 0xFFFCA5A5.toInt()
    const val RIPPLE = 0x33FFFFFF.toInt()

    val FONT_MEDIUM: Typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)

    fun dp(ctx: Context, value: Float): Int =
        (value * ctx.resources.displayMetrics.density + 0.5f).toInt()

    fun dpf(ctx: Context, value: Float): Float =
        value * ctx.resources.displayMetrics.density

    fun roundedBox(
        ctx: Context,
        fill: Int,
        radiusDp: Float,
        strokeColor: Int = 0,
        strokeDp: Float = 1f,
    ): GradientDrawable = GradientDrawable().apply {
        shape = GradientDrawable.RECTANGLE
        setColor(fill)
        cornerRadius = dpf(ctx, radiusDp)
        if (strokeColor != 0) setStroke(dp(ctx, strokeDp).coerceAtLeast(1), strokeColor)
    }

    fun rippleBox(
        ctx: Context,
        fill: Int,
        radiusDp: Float,
        strokeColor: Int = 0,
        strokeDp: Float = 1f,
        rippleColor: Int = RIPPLE,
    ): Drawable {
        val content = roundedBox(ctx, fill, radiusDp, strokeColor, strokeDp)
        val mask = roundedBox(ctx, Color.WHITE, radiusDp)
        return RippleDrawable(ColorStateList.valueOf(rippleColor), content, mask)
    }

    fun statusDot(ctx: Context, color: Int, sizeDp: Float = 8f): View {
        val size = dp(ctx, sizeDp)
        return View(ctx).apply {
            background = GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                setColor(color)
            }
            layoutParams = LinearLayout.LayoutParams(size, size).apply {
                gravity = Gravity.CENTER_VERTICAL
            }
        }
    }

    fun setDotColor(dot: View, color: Int) {
        (dot.background as? GradientDrawable)?.setColor(color)
    }

    fun divider(ctx: Context, horizontalMarginDp: Float = 0f): View = View(ctx).apply {
        setBackgroundColor(DIVIDER)
        val m = dp(ctx, horizontalMarginDp)
        layoutParams = LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(ctx, 1f).coerceAtLeast(1)).apply {
            marginStart = m
            marginEnd = m
        }
    }

    fun pillButton(
        ctx: Context,
        label: String,
        fill: Int,
        textColor: Int = TEXT_PRIMARY,
        strokeColor: Int = 0,
        radiusDp: Float = 10f,
        padHDp: Float = 16f,
        padVDp: Float = 9f,
        textSp: Float = 14f,
        onClick: () -> Unit,
    ): TextView = TextView(ctx).apply {
        text = label
        textSize = textSp
        typeface = FONT_MEDIUM
        setTextColor(textColor)
        gravity = Gravity.CENTER
        background = rippleBox(ctx, fill, radiusDp, strokeColor)
        setPadding(dp(ctx, padHDp), dp(ctx, padVDp), dp(ctx, padHDp), dp(ctx, padVDp))
        isClickable = true
        isFocusable = true
        setOnClickListener { onClick() }
    }

    fun styledSwitch(ctx: Context, checked: Boolean): SwitchCompat = SwitchCompat(ctx).apply {
        isChecked = checked
        isClickable = false // the whole row toggles it for a generous touch target
        isFocusable = false
        val states = arrayOf(
            intArrayOf(android.R.attr.state_checked),
            intArrayOf(),
        )
        thumbTintList = ColorStateList(states, intArrayOf(TEXT_PRIMARY, 0xFFCBD5E1.toInt()))
        trackTintList = ColorStateList(states, intArrayOf(ACCENT, 0xFF334155.toInt()))
    }
}
