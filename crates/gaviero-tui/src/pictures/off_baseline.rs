//! With pictures off, every preview and chat reply is laid out exactly as it
//! was before pictures existed: this dumps the layout of two samples and
//! compares it with the dump taken then (`testdata/off_baseline.txt`).

use std::fmt::Write as _;

use ratatui::style::Style;

use crate::panels::chat_markdown::{
    ChatLine, format_chat_markdown_mapped, format_chat_markdown_with_copy_buttons,
};

const MARKDOWN: &str = r#"# Reading list

Inline $x_i$ and \(a\), but it costs $5 and $10, and `$HOME` is a path.

$$x^2$$

$$
\sum_{i=0}^{n} x_i
= \frac{a}{b}
$$

\[ E = mc^2 \]

\[
\alpha + \beta
\]

```math
\int_0^1 f(x)\,dx
```

![plot](img.png)

A plot ![plot](img.png) inside a sentence, see `src/app.rs:42`.

| name | value |
|------|-------|
| $a$  | 1     |
| b    | **2** |

- first item
- second item with $y^2$
  - nested item
1. one
2. two

```sh
echo "$HOME" $x_i$
```

The end.
"#;

const LATEX: &str = r#"\documentclass{article}
\usepackage{amsmath}
\graphicspath{{figs/}{plots/}}
\newcommand{\R}{\mathbb{R}}
\title{A paper}
\begin{document}
\maketitle
\section{Introduction}\label{sec:intro}
Inline $x \in \R$ as in Section~\ref{sec:intro} and \eqref{eq:one}.

\begin{equation}\label{eq:one}
  f(x) = \sum_{i=0}^{n} x_i
\end{equation}

\begin{align}
  a &= b + c \\
  d &= e
\end{align}

\[ E = mc^2 \]

\includegraphics[width=3cm]{loose}

\begin{figure}
  \centering
  \includegraphics{plot}
  \caption{A plot}
\end{figure}

\begin{itemize}
  \item one
  \item two, with
  \[ y = z \]
\end{itemize}

Some text with \includegraphics{icon} inside.
\end{document}
"#;

fn dump_lines(out: &mut String, title: &str, lines: &[ChatLine]) {
    writeln!(out, "== {title}").unwrap();
    for line in lines {
        for seg in &line.segments {
            writeln!(out, "  {:?} {:?} {:?}", seg.text, seg.style, seg.href).unwrap();
        }
        // Field by field, not `{:?}` of the struct: a field added later must
        // not change the dump of rows that leave it empty.
        let copy = &line.copy;
        writeln!(
            out,
            "  copy skip={:?} join={:?} omit={:?} button={:?}",
            copy.skip, copy.join, copy.omit, copy.button
        )
        .unwrap();
    }
}

fn dump() -> String {
    let mut out = String::new();
    for width in [40, 100] {
        let (lines, map) = format_chat_markdown_mapped(MARKDOWN, width, Style::default());
        dump_lines(&mut out, &format!("markdown preview, width {width}, map {map:?}"), &lines);
        let lines = format_chat_markdown_with_copy_buttons(MARKDOWN, width, Style::default());
        dump_lines(&mut out, &format!("chat reply, width {width}"), &lines);
        let source = crate::editor::latex_preview::to_markdown(LATEX, None);
        let layout = crate::app::render::layout_preview(
            &source,
            &Default::default(),
            width,
            Style::default(),
        );
        dump_lines(
            &mut out,
            &format!("latex preview, width {width}, map {:?}", layout.source_map),
            &layout.lines,
        );
    }
    out
}

#[test]
fn pictures_off_matches_the_baseline() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/pictures/testdata/off_baseline.txt"
    );
    let got = dump();
    if std::env::var_os("UPDATE_PICTURES_BASELINE").is_some_and(|v| v == "1") {
        std::fs::write(path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(path).unwrap();
    for (i, (g, w)) in got.lines().zip(want.lines()).enumerate() {
        assert_eq!(g, w, "line {} of the dump", i + 1);
    }
    assert_eq!(got, want);
}
