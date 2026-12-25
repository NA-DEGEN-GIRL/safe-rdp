package io.github.na_degen_girl.saferdp;

import android.content.Context;
import android.view.View;
import android.view.ViewGroup;

/** Lays its children out like words: side by side, in as many rows as the width needs. */
final class Flow extends ViewGroup {
    Flow(Context c) {
        super(c);
    }

    @Override
    protected void onMeasure(int w, int h) {
        int width = MeasureSpec.getSize(w);
        int most = MeasureSpec.makeMeasureSpec(width, MeasureSpec.AT_MOST), any = MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED);
        for (int i = 0; i < getChildCount(); i++) getChildAt(i).measure(most, any);
        setMeasuredDimension(width, place(width, false));
    }

    @Override
    protected void onLayout(boolean changed, int l, int t, int r, int b) {
        place(r - l, true);
    }

    /** Goes along the rows, putting the children there if asked to; returns the height taken. */
    private int place(int width, boolean put) {
        int x = 0, y = 0, row = 0;
        for (int i = 0; i < getChildCount(); i++) {
            View v = getChildAt(i);
            int w = v.getMeasuredWidth(), h = v.getMeasuredHeight();
            if (x > 0 && x + w > width) {
                y += row;
                x = row = 0;
            }
            if (put) v.layout(x, y, x + w, y + h);
            x += w;
            row = Math.max(row, h);
        }
        return y + row;
    }
}
