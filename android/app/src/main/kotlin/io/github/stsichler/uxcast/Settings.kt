package io.github.stsichler.uxcast

import android.app.Activity
import android.app.AlertDialog
import android.content.Context
import android.content.SharedPreferences
import android.view.View
import android.widget.AdapterView
import android.widget.ArrayAdapter
import android.widget.LinearLayout
import android.widget.Spinner
import android.widget.TextView

/** Something to set, in the order of the dialog. The values are as `uxcast cast` takes them. */
enum class Setting(val option: String, private val title: Int, private val values: List<String>, private val default: String) {
    FPS("fps", R.string.fps, listOf("30", "50", "60"), "30"),
    ZOOM("zoom", R.string.zoom, listOf("fit", "fill", "stretch"), "fit"),
    BITRATE("bitrate", R.string.bitrate, listOf("3000", "6000", "10000", "15000"), "6000"),

    /** Without what the sound comes late, see [SoundDelay]. */
    LATENCY("latency", R.string.latency, listOf("50", "100", "200", "400"), "100");

    fun get(preferences: SharedPreferences): String =
        preferences.getString(option, null)?.takeIf { it in values } ?: default

    private fun label(context: Context, value: String): String = when (this) {
        FPS, LATENCY -> value
        ZOOM -> context.resources.getStringArray(R.array.zoom)[values.indexOf(value)]
        BITRATE -> "${value.toInt() / 1000}"
    }

    private fun addTo(rows: LinearLayout, preferences: SharedPreferences) {
        val context = rows.context
        val row = View.inflate(context, R.layout.setting, null)
        row.findViewById<TextView>(R.id.title).setText(title)
        val chooser = row.findViewById<Spinner>(R.id.value)
        chooser.contentDescription = context.getString(title)
        chooser.adapter = choices(context, values.map { label(context, it) })
        chooser.setSelection(values.indexOf(get(preferences)))
        chooser.onItemSelectedListener = object : AdapterView.OnItemSelectedListener {
            override fun onItemSelected(parent: AdapterView<*>?, view: View?, position: Int, id: Long) =
                preferences.edit().putString(option, values[position]).apply()

            override fun onNothingSelected(parent: AdapterView<*>?) = Unit
        }
        rows.addView(row)
    }

    companion object {
        /** Changes are kept at once and used by the next cast. */
        fun showDialog(activity: Activity, preferences: SharedPreferences): AlertDialog {
            val view = View.inflate(activity, R.layout.settings, null)
            val rows = view.findViewById<LinearLayout>(R.id.rows)
            entries.forEach { it.addTo(rows, preferences) }
            return AlertDialog.Builder(activity)
                .setTitle(R.string.settings)
                .setView(view)
                .setPositiveButton(R.string.close, null)
                .show()
        }
    }
}

/** For a [Spinner]. */
fun choices(context: Context, texts: List<String>) = ArrayAdapter(context, R.layout.chosen, texts).apply {
    setDropDownViewResource(R.layout.choice)
}
