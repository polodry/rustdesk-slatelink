package dev.slatelink.s9

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.view.View

/**
 * Input-only mode's screen: a static grid (thick lines with thin ones in between), drawn once.
 * It never animates or redraws, so the tablet spends nothing on the display while the controller,
 * touch and pen go to the PC. Not touchable and not focusable: touches pass through to the input
 * surface below, which keeps focus (and its unbuffered joystick dispatch).
 */
class InputGridView(ctx: Context) : View(ctx) {
    private val dp = resources.displayMetrics.density
    private val major = Paint().apply { color = 0xFF283244.toInt(); strokeWidth = 2f * dp }
    private val minor = Paint().apply { color = 0xFF171E2B.toInt(); strokeWidth = 1f * dp }
    private val center = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = 0xFF3B82F6.toInt()
        alpha = 110
        strokeWidth = 2f * dp
        strokeCap = Paint.Cap.ROUND
    }
    private val labelPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = 0x6694A3B8
        textSize = 13f * dp
        typeface = UiTheme.FONT_MEDIUM
        textAlign = Paint.Align.CENTER
    }

    init {
        isClickable = false
        isFocusable = false
        isFocusableInTouchMode = false
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        setBackgroundColor(Color.rgb(0x0A, 0x0E, 0x16))
    }

    override fun onDraw(canvas: Canvas) {
        val step = 24f * dp          // thin lines
        val every = 5                // every 5th line is thick (120 dp squares)
        // Centre the grid so the thick lines cross in the middle of the screen.
        val cx = width / 2f
        val cy = height / 2f
        var i = -(cx / step).toInt() - 1
        while (cx + i * step <= width) {
            val x = cx + i * step
            canvas.drawLine(x, 0f, x, height.toFloat(), if (i % every == 0) major else minor)
            i++
        }
        i = -(cy / step).toInt() - 1
        while (cy + i * step <= height) {
            val y = cy + i * step
            canvas.drawLine(0f, y, width.toFloat(), y, if (i % every == 0) major else minor)
            i++
        }
        val arm = 10f * dp
        canvas.drawLine(cx - arm, cy, cx + arm, cy, center)
        canvas.drawLine(cx, cy - arm, cx, cy + arm, center)
        canvas.drawText(
            "Input-Only Mode  ·  S Pen, Touch & Controller Active",
            cx,
            height - 24f * dp,
            labelPaint,
        )
    }

    override fun onTouchEvent(event: android.view.MotionEvent?): Boolean = false // pass through
}
