package dev.slatelink.s9

import android.app.Dialog
import android.content.Context
import android.graphics.Color
import android.graphics.drawable.ColorDrawable
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.Window
import android.view.WindowManager
import android.widget.EditText
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.appcompat.widget.SwitchCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat

/**
 * Dark-glass tablet settings sheet: grouped cards, segmented transport/display pickers,
 * chip-based PC picker, and clear primary/destructive actions.
 */
internal object SettingsDialog {
    private val PC_MODE_ITEMS = listOf(
        "pc" to "PC Panel",
        "mirror" to "Mirror",
        "extend" to "Extend",
        "pen_only" to "Input Only",
    )

    fun show(
        ctx: Context,
        initial: Settings,
        currentSettings: () -> Settings,
        status: SlateLinkSession.Status,
        discoveredPcs: List<String>,
        onApply: (Settings) -> Unit,
        onStopPcAndExit: () -> Unit,
        onDismiss: () -> Unit,
    ): Dialog {
        val dialog = Dialog(ctx).apply {
            requestWindowFeature(Window.FEATURE_NO_TITLE)
            setCanceledOnTouchOutside(true)
        }

        // Mutable working state for segmented / chip pickers
        var transportIdx = when {
            initial.useUsb -> 0
            initial.directMode -> 2
            else -> 1
        }
        var selectedPcMode = initial.pcMode
        var selectedPcName = initial.pcName

        val pcChoices = buildList {
            add("")
            addAll(discoveredPcs)
            if (initial.pcName.isNotEmpty() && initial.pcName !in this) add(initial.pcName)
        }

        // ---- root card
        val card = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            background = UiTheme.roundedBox(ctx, UiTheme.SURFACE_CARD, 22f, UiTheme.BORDER_STRONG, 1f)
            elevation = UiTheme.dpf(ctx, 16f)
        }

        // ---- header
        val header = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(UiTheme.dp(ctx, 22f), UiTheme.dp(ctx, 18f), UiTheme.dp(ctx, 16f), UiTheme.dp(ctx, 14f))
        }
        val titleCol = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        titleCol.addView(TextView(ctx).apply {
            text = "SlateLink Settings"
            textSize = 19f
            typeface = UiTheme.FONT_MEDIUM
            setTextColor(UiTheme.TEXT_PRIMARY)
        })
        val subLine = buildString {
            append(status.link.ifEmpty { if (initial.useUsb) "USB-C" else "Wi-Fi" })
            val pc = status.pc.removePrefix("PC: ").trim()
            if (pc.isNotEmpty()) append("  ·  ").append(pc)
            if (initial.gameMode) append("  ·  Game Mode")
        }
        titleCol.addView(TextView(ctx).apply {
            text = subLine
            textSize = 12.5f
            setTextColor(UiTheme.TEXT_SECONDARY)
            setPadding(0, UiTheme.dp(ctx, 2f), 0, 0)
        })
        header.addView(titleCol)
        header.addView(
            UiTheme.pillButton(
                ctx,
                label = "✕",
                fill = UiTheme.SURFACE_SECTION,
                textColor = UiTheme.TEXT_SECONDARY,
                strokeColor = UiTheme.BORDER_SUBTLE,
                radiusDp = 18f,
                padHDp = 12f,
                padVDp = 6f,
                textSp = 14f,
            ) { dialog.dismiss() }
        )
        card.addView(header)
        card.addView(UiTheme.divider(ctx))

        // ---- scrollable content
        val body = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(UiTheme.dp(ctx, 20f), UiTheme.dp(ctx, 16f), UiTheme.dp(ctx, 20f), UiTheme.dp(ctx, 16f))
        }

        fun sectionHeader(title: String, first: Boolean = false): TextView = TextView(ctx).apply {
            text = title.uppercase()
            textSize = 11f
            typeface = UiTheme.FONT_MEDIUM
            letterSpacing = 0.08f
            setTextColor(UiTheme.TEXT_SECONDARY)
            setPadding(
                UiTheme.dp(ctx, 4f),
                UiTheme.dp(ctx, if (first) 0f else 18f),
                0,
                UiTheme.dp(ctx, 8f),
            )
        }

        fun sectionCard(): LinearLayout = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            background = UiTheme.roundedBox(ctx, UiTheme.SURFACE_SECTION, 14f, UiTheme.BORDER_SUBTLE, 1f)
            setPadding(UiTheme.dp(ctx, 14f), UiTheme.dp(ctx, 6f), UiTheme.dp(ctx, 14f), UiTheme.dp(ctx, 6f))
        }

        fun segmentedControl(
            labels: List<String>,
            initialIndex: Int,
            onSelected: (Int) -> Unit,
        ): LinearLayout {
            val buttons = ArrayList<TextView>(labels.size)
            var active = initialIndex.coerceIn(0, labels.lastIndex)
            fun paint() {
                buttons.forEachIndexed { idx, b ->
                    val on = idx == active
                    b.background = UiTheme.rippleBox(
                        ctx,
                        fill = if (on) UiTheme.ACCENT else Color.TRANSPARENT,
                        radiusDp = 9f,
                        strokeColor = if (on) UiTheme.ACCENT_BORDER else 0,
                    )
                    b.setTextColor(if (on) UiTheme.TEXT_PRIMARY else UiTheme.TEXT_SECONDARY)
                }
            }
            return LinearLayout(ctx).apply {
                orientation = LinearLayout.HORIZONTAL
                background = UiTheme.roundedBox(ctx, UiTheme.SURFACE_INPUT, 12f, UiTheme.BORDER_SUBTLE, 1f)
                val p = UiTheme.dp(ctx, 4f)
                setPadding(p, p, p, p)
                labels.forEachIndexed { idx, label ->
                    val btn = TextView(ctx).apply {
                        text = label
                        textSize = 13f
                        typeface = UiTheme.FONT_MEDIUM
                        gravity = Gravity.CENTER
                        maxLines = 1
                        setPadding(UiTheme.dp(ctx, 8f), UiTheme.dp(ctx, 9f), UiTheme.dp(ctx, 8f), UiTheme.dp(ctx, 9f))
                        isClickable = true
                        isFocusable = true
                        setOnClickListener {
                            if (active != idx) {
                                active = idx
                                paint()
                                onSelected(idx)
                            }
                        }
                    }
                    buttons += btn
                    addView(btn, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
                }
                paint()
            }
        }

        class ToggleRow(val row: LinearLayout, val toggle: SwitchCompat) {
            fun setRowEnabled(enabled: Boolean) {
                row.isEnabled = enabled
                row.alpha = if (enabled) 1f else 0.45f
            }
        }

        fun addToggle(
            parent: LinearLayout,
            title: String,
            subtitle: String,
            checked: Boolean,
            dividerAbove: Boolean = true,
            onChanged: ((Boolean) -> Unit)? = null,
        ): ToggleRow {
            if (dividerAbove) parent.addView(UiTheme.divider(ctx))
            val sw = UiTheme.styledSwitch(ctx, checked)
            val row = LinearLayout(ctx).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                background = UiTheme.rippleBox(ctx, Color.TRANSPARENT, 10f)
                setPadding(UiTheme.dp(ctx, 4f), UiTheme.dp(ctx, 11f), UiTheme.dp(ctx, 4f), UiTheme.dp(ctx, 11f))
                isClickable = true
                isFocusable = true
            }
            val textCol = LinearLayout(ctx).apply {
                orientation = LinearLayout.VERTICAL
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = UiTheme.dp(ctx, 14f)
                }
            }
            textCol.addView(TextView(ctx).apply {
                text = title
                textSize = 14.5f
                typeface = UiTheme.FONT_MEDIUM
                setTextColor(UiTheme.TEXT_PRIMARY)
            })
            textCol.addView(TextView(ctx).apply {
                text = subtitle
                textSize = 12f
                setTextColor(UiTheme.TEXT_SECONDARY)
                setPadding(0, UiTheme.dp(ctx, 2f), 0, 0)
            })
            row.addView(textCol)
            row.addView(sw)
            row.setOnClickListener {
                if (!row.isEnabled) return@setOnClickListener
                sw.isChecked = !sw.isChecked
                onChanged?.invoke(sw.isChecked)
            }
            parent.addView(row)
            return ToggleRow(row, sw)
        }

        // ============================================================ 1. Connection
        body.addView(sectionHeader("Connection", first = true))
        val connCard = sectionCard()

        val wifiExtra = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, UiTheme.dp(ctx, 10f), 0, UiTheme.dp(ctx, 6f))
        }
        val transportHint = TextView(ctx).apply {
            textSize = 12f
            setTextColor(UiTheme.TEXT_SECONDARY)
            setPadding(UiTheme.dp(ctx, 4f), UiTheme.dp(ctx, 8f), UiTheme.dp(ctx, 4f), UiTheme.dp(ctx, 4f))
        }
        fun updateTransportUi() {
            transportHint.text = when (transportIdx) {
                0 -> "Lowest latency over USB-C cable (ADB reverse tunnel)."
                2 -> "Tablet hosts a direct 5 GHz Wi-Fi link; laptop joins automatically."
                else -> "Streams over your LAN Wi-Fi; PCs on the network are found automatically."
            }
            wifiExtra.visibility = if (transportIdx == 0) View.GONE else View.VISIBLE
        }

        connCard.addView(
            segmentedControl(listOf("USB-C", "Wi-Fi", "Direct Wi-Fi"), transportIdx) { idx ->
                transportIdx = idx
                updateTransportUi()
            },
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = UiTheme.dp(ctx, 8f)
            }
        )
        connCard.addView(transportHint)

        // PC chips (only shown in Wi-Fi / Direct modes)
        wifiExtra.addView(UiTheme.divider(ctx))
        wifiExtra.addView(TextView(ctx).apply {
            text = "Target PC"
            textSize = 12.5f
            typeface = UiTheme.FONT_MEDIUM
            setTextColor(UiTheme.TEXT_SECONDARY)
            setPadding(UiTheme.dp(ctx, 4f), UiTheme.dp(ctx, 10f), 0, UiTheme.dp(ctx, 6f))
        })
        val chipButtons = ArrayList<TextView>(pcChoices.size)
        fun paintPcChips() {
            chipButtons.forEachIndexed { i, chip ->
                val on = pcChoices[i] == selectedPcName
                chip.background = UiTheme.rippleBox(
                    ctx,
                    fill = if (on) UiTheme.ACCENT_SOFT else UiTheme.SURFACE_INPUT,
                    radiusDp = 999f,
                    strokeColor = if (on) UiTheme.ACCENT else UiTheme.BORDER_SUBTLE,
                )
                chip.setTextColor(if (on) UiTheme.TEXT_PRIMARY else UiTheme.TEXT_SECONDARY)
            }
        }
        val chipRow = LinearLayout(ctx).apply { orientation = LinearLayout.HORIZONTAL }
        pcChoices.forEachIndexed { idx, name ->
            val chip = TextView(ctx).apply {
                text = if (name.isEmpty()) "Automatic" else name
                textSize = 13f
                typeface = UiTheme.FONT_MEDIUM
                setPadding(UiTheme.dp(ctx, 14f), UiTheme.dp(ctx, 7f), UiTheme.dp(ctx, 14f), UiTheme.dp(ctx, 7f))
                isClickable = true
                isFocusable = true
                setOnClickListener {
                    selectedPcName = pcChoices[idx]
                    paintPcChips()
                }
            }
            chipButtons += chip
            chipRow.addView(chip, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                marginEnd = UiTheme.dp(ctx, 8f)
            })
        }
        paintPcChips()
        wifiExtra.addView(HorizontalScrollView(ctx).apply {
            isHorizontalScrollBarEnabled = false
            addView(chipRow)
        })

        val ipInput = EditText(ctx).apply {
            hint = "Fallback IP (auto-discovered by default)"
            setText(initial.hostIp)
            textSize = 14f
            setTextColor(UiTheme.TEXT_PRIMARY)
            setHintTextColor(UiTheme.TEXT_MUTED)
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            isSingleLine = true
            background = UiTheme.roundedBox(ctx, UiTheme.SURFACE_INPUT, 10f, UiTheme.BORDER_SUBTLE, 1f)
            setPadding(UiTheme.dp(ctx, 12f), UiTheme.dp(ctx, 10f), UiTheme.dp(ctx, 12f), UiTheme.dp(ctx, 10f))
        }
        wifiExtra.addView(
            ipInput,
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = UiTheme.dp(ctx, 10f)
            }
        )
        connCard.addView(wifiExtra)
        updateTransportUi()
        body.addView(connCard)

        // ============================================================ 2. Display & Performance
        body.addView(sectionHeader("Display & Performance"))
        val displayCard = sectionCard()
        displayCard.addView(TextView(ctx).apply {
            text = "PC Display Mode"
            textSize = 12.5f
            typeface = UiTheme.FONT_MEDIUM
            setTextColor(UiTheme.TEXT_SECONDARY)
            setPadding(UiTheme.dp(ctx, 4f), UiTheme.dp(ctx, 8f), 0, UiTheme.dp(ctx, 6f))
        })
        displayCard.addView(
            segmentedControl(
                PC_MODE_ITEMS.map { it.second },
                PC_MODE_ITEMS.indexOfFirst { it.first == selectedPcMode }.coerceAtLeast(0),
            ) { idx -> selectedPcMode = PC_MODE_ITEMS[idx].first },
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                bottomMargin = UiTheme.dp(ctx, 8f)
            }
        )
        val gameRow = addToggle(
            displayCard,
            "Game mode",
            "1280×800 stream, fastest encoder and smaller audio buffer for lowest latency",
            initial.gameMode,
        )
        val aspectRow = addToggle(
            displayCard,
            "Preserve aspect ratio",
            "Keep 1:1 S Pen coordinate mapping without stretching",
            initial.aspectFit,
        )
        val audioRow = addToggle(
            displayCard,
            "PC audio on tablet",
            "Stream desktop audio to tablet speakers or headphones",
            initial.audioEnabled,
        )
        val micRow = addToggle(
            displayCard,
            "Tablet mic on PC",
            "Use the tablet's microphone on the PC (\"SlateLink Tablet Mic\") while SlateLink is open",
            initial.micEnabled,
        )
        body.addView(displayCard)

        // ============================================================ 3. Input & Stylus
        body.addView(sectionHeader("Input & Stylus"))
        val inputCard = sectionCard()
        var touchpadRow: ToggleRow? = null
        val touchRow = addToggle(
            inputCard,
            "Finger touch",
            "Control the PC with fingers on screen",
            initial.touchEnabled,
            dividerAbove = false,
        ) { enabled -> touchpadRow?.setRowEnabled(enabled) }
        touchpadRow = addToggle(
            inputCard,
            "Touchpad mode",
            "Trackpad gestures & 2-finger right-click (off = direct touchscreen)",
            initial.touchpadMode,
        ).apply { setRowEnabled(initial.touchEnabled) }
        val palmRow = addToggle(
            inputCard,
            "Palm rejection",
            "Ignore accidental finger touches while the S Pen is near",
            initial.palmRejection,
        )
        val forwardRow = addToggle(
            inputCard,
            "Keyboard & mouse forwarding",
            "Forward external keyboards and mice connected to the tablet",
            initial.forwardInput,
        )
        val gamepadRow = addToggle(
            inputCard,
            "Game controllers",
            "Forward connected controllers to the PC as virtual Xbox pads",
            initial.gamepad,
        )
        body.addView(inputCard)

        // ============================================================ 4. Integration & Tablet
        body.addView(sectionHeader("Integration & Tablet"))
        val sysCard = sectionCard()
        val pcAutoRow = addToggle(
            sysCard,
            "Auto-start PC host",
            "Start and stop SlateLink on the PC automatically with this app",
            initial.pcAuto,
            dividerAbove = false,
        )
        val clipRow = addToggle(
            sysCard,
            "Clipboard & file sharing",
            "Sync text, images and dropped files both ways with the PC",
            initial.clipboard,
        )
        val gesturesRow = addToggle(
            sysCard,
            "Block Android gestures",
            "Prevent edge Back swipes, 3/4-finger gestures and edge panels while open",
            initial.blockGestures,
        )
        val pinRow = addToggle(
            sysCard,
            "Pin app",
            "Block accidental Home / Recents swipes (swipe up and hold to unpin)",
            initial.pinApp,
        )
        body.addView(sysCard)

        val scroll = ScrollView(ctx).apply {
            isVerticalScrollBarEnabled = true
            overScrollMode = View.OVER_SCROLL_IF_CONTENT_SCROLLS
            addView(body)
        }
        card.addView(scroll, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
        card.addView(UiTheme.divider(ctx))

        // ---- sticky footer
        val footer = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(UiTheme.dp(ctx, 18f), UiTheme.dp(ctx, 12f), UiTheme.dp(ctx, 18f), UiTheme.dp(ctx, 14f))
        }
        footer.addView(
            UiTheme.pillButton(
                ctx,
                label = "Stop PC & Exit",
                fill = UiTheme.DANGER_BG,
                textColor = UiTheme.DANGER_TEXT,
                strokeColor = UiTheme.DANGER_BORDER,
                radiusDp = 10f,
                padHDp = 14f,
                padVDp = 10f,
                textSp = 13.5f,
            ) {
                dialog.dismiss()
                onStopPcAndExit()
            }
        )
        footer.addView(View(ctx), LinearLayout.LayoutParams(0, 1, 1f))
        footer.addView(
            UiTheme.pillButton(
                ctx,
                label = "Cancel",
                fill = Color.TRANSPARENT,
                textColor = UiTheme.TEXT_SECONDARY,
                radiusDp = 10f,
                padHDp = 14f,
                padVDp = 10f,
                textSp = 14f,
            ) { dialog.dismiss() }.apply {
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                ).apply { marginEnd = UiTheme.dp(ctx, 8f) }
            }
        )
        footer.addView(
            UiTheme.pillButton(
                ctx,
                label = "Apply",
                fill = UiTheme.ACCENT,
                textColor = UiTheme.TEXT_PRIMARY,
                strokeColor = UiTheme.ACCENT_BORDER,
                radiusDp = 10f,
                padHDp = 20f,
                padVDp = 10f,
                textSp = 14f,
            ) {
                val typed = ipInput.text.toString().trim()
                val current = currentSettings()
                val updated = current.copy(
                    useUsb = transportIdx == 0,
                    directMode = transportIdx == 2,
                    hostIp = if (typed.isNotEmpty() && typed != initial.hostIp) typed else current.hostIp,
                    aspectFit = aspectRow.toggle.isChecked,
                    touchEnabled = touchRow.toggle.isChecked,
                    touchpadMode = touchpadRow.toggle.isChecked,
                    palmRejection = palmRow.toggle.isChecked,
                    forwardInput = forwardRow.toggle.isChecked,
                    audioEnabled = audioRow.toggle.isChecked,
                    micEnabled = micRow.toggle.isChecked,
                    pcAuto = pcAutoRow.toggle.isChecked,
                    pinApp = pinRow.toggle.isChecked,
                    clipboard = clipRow.toggle.isChecked,
                    gamepad = gamepadRow.toggle.isChecked,
                    blockGestures = gesturesRow.toggle.isChecked,
                    gameMode = gameRow.toggle.isChecked,
                    pcName = selectedPcName,
                    pcMode = selectedPcMode,
                )
                dialog.dismiss()
                onApply(updated)
            }
        )
        card.addView(footer)

        val frame = android.widget.FrameLayout(ctx).apply {
            val pad = UiTheme.dp(ctx, 20f)
            setPadding(pad, pad, pad, pad)
            addView(
                card,
                android.widget.FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    Gravity.CENTER,
                )
            )
            setOnClickListener { dialog.dismiss() }
        }
        card.isClickable = true // clicks inside the sheet don't dismiss via the backdrop
        ViewCompat.setOnApplyWindowInsetsListener(frame) { v, insets ->
            val pad = UiTheme.dp(ctx, 20f)
            val imeBottom = insets.getInsets(WindowInsetsCompat.Type.ime()).bottom
            val cutout = insets.getInsets(WindowInsetsCompat.Type.displayCutout())
            v.setPadding(pad + cutout.left, pad + cutout.top, pad + cutout.right, pad + maxOf(imeBottom, cutout.bottom))
            insets
        }
        dialog.setContentView(frame)
        dialog.setOnDismissListener { onDismiss() }
        dialog.window?.let { w ->
            w.setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
            w.setDimAmount(0.65f)
            // We handle IME height ourselves via frame padding; prevent OEM double-panning.
            w.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_NOTHING)
            val dm = ctx.resources.displayMetrics
            val width = dm.widthPixels.coerceAtMost(UiTheme.dp(ctx, 640f))
            w.setLayout(width, ViewGroup.LayoutParams.MATCH_PARENT)
            WindowCompat.setDecorFitsSystemWindows(w, false)
            WindowInsetsControllerCompat(w, w.decorView).apply {
                hide(WindowInsetsCompat.Type.systemBars())
                systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            }
        }
        dialog.show()
        return dialog
    }
}
