---
name: styrman-show
description: Show the user an image or PDF on their phone through Styrman (`styr show <file>`). Use it when you make or find something they'd want to look at, such as a plot, figure, screenshot, diagram or rendered page, or when they ask to see one.
---
# Showing files on the user's phone

The user follows this session on their phone with Styrman. Text reaches them on its own, but files you make don't. To put one in front of them:

```sh
styr show path/to/figure.png -m "UMAP of the oligodendrocyte lineage, coloured by state"
styr show a.png b.png c.png -m "The three panels of figure 2"
```

- Works for images (png, jpg, gif, webp, heic, tiff, svg) and PDFs, up to 25 MB each.
- It shows in this conversation on the phone; tap to open it full screen. Styrman keeps a copy, so you can overwrite the file afterwards.
- Use `-m` for one line about what it shows (the caption goes under the set).
- Show what's worth looking at: a finished figure or a key result, not every intermediate file. Several related panels go in one call.
- Still say what the figure shows in your reply; the user may read the text first.
- If it says the session isn't shared, the user hasn't shared this session with their phone: mention the file's path instead.
- If it fails with "Operation not permitted", your sandbox blocked Styrman's socket: ask to run it outside the sandbox if you can; otherwise tell the user that `styr setup` can allow it.
