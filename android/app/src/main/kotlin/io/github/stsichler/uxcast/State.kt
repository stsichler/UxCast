package io.github.stsichler.uxcast

import android.os.Bundle

/** What the service tells the window. */
data class State(
    val text: String,
    val running: Boolean,
    val question: Question = Question.NONE,
    /** The key to trust. */
    val key: String = "",
    val receiver: String = "",
    /** The receiver gets pictures. */
    val streaming: Boolean = false,
) {
    enum class Question { NONE, TRUST, PIN }

    fun toBundle() = Bundle().apply {
        putString("text", text)
        putBoolean("running", running)
        putString("question", question.name)
        putString("key", key)
        putString("receiver", receiver)
        putBoolean("streaming", streaming)
    }

    companion object {
        fun from(b: Bundle) = State(
            b.getString("text", ""),
            b.getBoolean("running"),
            Question.valueOf(b.getString("question", Question.NONE.name)),
            b.getString("key", ""),
            b.getString("receiver", ""),
            b.getBoolean("streaming"),
        )
    }
}
