package io.github.stsichler.uxcast

/** The same as a small window over the current app, for [CastTile]. Closes when the cast runs. */
class TileActivity : MainActivity() {
    override fun show(new: State) {
        super.show(new)
        // Whoever taps beside it would miss a question
        setFinishOnTouchOutside(!new.running)
        if (new.streaming) finish()
    }
}
