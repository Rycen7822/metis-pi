pub(super) fn lookup_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "varkappa" => "ϰ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "hbar" => "ℏ",
        "ell" => "ℓ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "aleph" => "ℵ",
        "beth" => "ℶ",
        "gimel" => "ℷ",
        "daleth" => "ℸ",
        "imath" => "ı",
        "jmath" => "ȷ",
        "prime" => "′",
        "angle" => "∠",
        "dagger" => "†",
        "ddagger" => "‡",
        "pm" => "±",
        "mp" => "∓",
        "times" => "×",
        "cdot" => "·",
        "div" => "÷",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "∙",
        "oplus" => "⊕",
        "ominus" => "⊖",
        "otimes" => "⊗",
        "oslash" => "⊘",
        "odot" => "⊙",
        "bigcirc" => "○",
        "amalg" => "⨿",
        "uplus" => "⊎",
        "sqcap" => "⊓",
        "sqcup" => "⊔",
        "le" | "leq" | "leqslant" => "≤",
        "ge" | "geq" | "geqslant" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "propto" => "∝",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "asymp" => "≍",
        "doteq" => "≐",
        "lesssim" => "≲",
        "gtrsim" => "≳",
        "ll" => "≪",
        "gg" => "≫",
        "prec" => "≺",
        "preceq" => "≼",
        "succ" => "≻",
        "succeq" => "≽",
        "perp" => "⊥",
        "parallel" => "∥",
        "mid" => "∣",
        "equiv" => "≡",
        "vdash" => "⊢",
        "dashv" => "⊣",
        "models" => "⊨",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "sqsubset" => "⊏",
        "sqsubseteq" => "⊑",
        "sqsupset" => "⊐",
        "sqsupseteq" => "⊒",
        "cup" => "∪",
        "cap" => "∩",
        "bigcup" => "⋃",
        "bigcap" => "⋂",
        "bigwedge" => "⋀",
        "bigvee" => "⋁",
        "bigsqcup" => "⨆",
        "biguplus" => "⨄",
        "bigoplus" => "⨁",
        "bigotimes" => "⨂",
        "bigodot" => "⨀",
        "setminus" => "∖",
        "emptyset" | "varnothing" => "∅",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "neg" | "lnot" => "¬",
        "top" => "⊤",
        "bot" => "⊥",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "therefore" => "∴",
        "because" => "∵",
        "triangle" => "△",
        "square" => "□",
        "lozenge" => "◊",
        "checkmark" => "✓",
        "complement" => "∁",
        "wp" => "℘",
        "to" | "rightarrow" | "longrightarrow" => "→",
        "leftarrow" | "longleftarrow" | "gets" => "←",
        "leftrightarrow" | "longleftrightarrow" => "↔",
        "hookleftarrow" => "↩",
        "hookrightarrow" => "↪",
        "mapsto" | "longmapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "updownarrow" => "↕",
        "Leftarrow" | "Longleftarrow" | "impliedby" => "⇐",
        "Rightarrow" | "Longrightarrow" | "implies" => "⇒",
        "Leftrightarrow" | "Longleftrightarrow" | "iff" => "⇔",
        "ldots" | "dots" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "colon" => ":",
        _ => return lookup_delimiter(cmd),
    })
}

pub(super) fn lookup_delimiter(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "langle" => "⟨",
        "rangle" => "⟩",
        "lbrace" | "{" => "{",
        "rbrace" | "}" => "}",
        "lbrack" => "[",
        "rbrack" => "]",
        "vert" | "lvert" | "rvert" => "|",
        "Vert" | "lVert" | "rVert" | "|" => "‖",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "backslash" => "\\",
        _ => return None,
    })
}

pub(super) fn is_display_operator(cmd: &str) -> bool {
    matches!(
        cmd,
        "sum"
            | "prod"
            | "coprod"
            | "int"
            | "iint"
            | "iiint"
            | "oint"
            | "bigcup"
            | "bigcap"
            | "bigwedge"
            | "bigvee"
            | "bigsqcup"
            | "biguplus"
            | "bigoplus"
            | "bigotimes"
            | "bigodot"
    )
}

pub(super) fn is_named_operator(cmd: &str) -> bool {
    matches!(
        cmd,
        "arccos"
            | "arcsin"
            | "arctan"
            | "arg"
            | "argmax"
            | "argmin"
            | "cos"
            | "cosh"
            | "cot"
            | "coth"
            | "csc"
            | "deg"
            | "det"
            | "dim"
            | "exp"
            | "gcd"
            | "hom"
            | "inf"
            | "injlim"
            | "ker"
            | "lg"
            | "lim"
            | "liminf"
            | "limsup"
            | "ln"
            | "log"
            | "max"
            | "min"
            | "Pr"
            | "projlim"
            | "sec"
            | "sin"
            | "sinh"
            | "sup"
            | "tan"
            | "tanh"
    )
}

pub(super) fn lookup_negated(sym: &str) -> Option<&'static str> {
    Some(match sym {
        "<" => "≮",
        ">" => "≯",
        "=" => "≠",
        "∈" => "∉",
        "∋" => "∌",
        "∣" => "∤",
        "∥" => "∦",
        "∼" => "≁",
        "≃" => "≄",
        "≅" => "≇",
        "≈" => "≉",
        "≡" => "≢",
        "≤" => "≰",
        "≥" => "≱",
        "≺" => "⊀",
        "≻" => "⊁",
        "⊂" => "⊄",
        "⊃" => "⊅",
        "⊆" => "⊈",
        "⊇" => "⊉",
        "⊢" => "⊬",
        "⊨" => "⊭",
        "↔" => "↮",
        "←" => "↚",
        "→" => "↛",
        "⇒" => "⇏",
        "⇐" => "⇍",
        "⇔" => "⇎",
        "≼" => "⋠",
        "≽" => "⋡",
        _ => return None,
    })
}

pub(super) fn lookup_blackboard(ch: char) -> Option<char> {
    Some(match ch {
        'C' => 'ℂ',
        'E' => '𝔼',
        'H' => 'ℍ',
        'I' => '𝕀',
        'N' => 'ℕ',
        'P' => 'ℙ',
        'Q' => 'ℚ',
        'R' => 'ℝ',
        'Z' => 'ℤ',
        '1' => '𝟙',
        _ => return None,
    })
}

pub(super) fn lookup_mathcal(ch: char) -> Option<char> {
    let idx = "ABCDEFGHIJKLMNOPQRSTUVWXYZ".find(ch)?;
    "𝒜ℬ𝒞𝒟ℰℱ𝒢ℋℐ𝒥𝒦ℒℳ𝒩𝒪𝒫𝒬ℛ𝒮𝒯𝒰𝒱𝒲𝒳𝒴𝒵".chars().nth(idx)
}

pub(super) fn lookup_superscript(ch: char) -> Option<char> {
    let idx = "0123456789+-=()abcdefghijklmnoprstuvwxyz∘".chars().position(|c| c == ch)?;
    "⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻⁼⁽⁾ᵃᵇᶜᵈᵉᶠᵍʰⁱʲᵏˡᵐⁿᵒᵖʳˢᵗᵘᵛʷˣʸᶻ°".chars().nth(idx)
}

pub(super) fn lookup_subscript(ch: char) -> Option<char> {
    let idx = "0123456789+-=()aehijklmnoprstuvx".chars().position(|c| c == ch)?;
    "₀₁₂₃₄₅₆₇₈₉₊₋₌₍₎ₐₑₕᵢⱼₖₗₘₙₒₚᵣₛₜᵤᵥₓ".chars().nth(idx)
}

pub(super) fn lookup_accent(cmd: &str) -> Option<char> {
    Some(match cmd {
        "hat" | "widehat" => '\u{0302}',
        "bar" | "overline" => '\u{0304}',
        "tilde" | "widetilde" => '\u{0303}',
        "vec" | "overrightarrow" => '\u{20D7}',
        "dot" => '\u{0307}',
        "ddot" => '\u{0308}',
        "acute" => '\u{0301}',
        "grave" => '\u{0300}',
        "breve" => '\u{0306}',
        "check" => '\u{030C}',
        "mathring" => '\u{030A}',
        "underline" => '\u{0332}',
        _ => return None,
    })
}

pub(super) fn is_size_delimiter(cmd: &str) -> bool {
    matches!(
        cmd,
        "left"
            | "right"
            | "middle"
            | "big"
            | "Big"
            | "bigg"
            | "Bigg"
            | "bigl"
            | "Bigl"
            | "biggl"
            | "Biggl"
            | "bigr"
            | "Bigr"
            | "biggr"
            | "Biggr"
    )
}

pub(super) fn is_style_wrapper(cmd: &str) -> bool {
    matches!(
        cmd,
        "mathrm"
            | "mathbf"
            | "mathit"
            | "mathnormal"
            | "mathsf"
            | "mathtt"
            | "mathup"
            | "mathfrak"
            | "mathscr"
            | "bm"
            | "boldsymbol"
            | "pmb"
            | "emph"
            | "smash"
    )
}

pub(super) fn is_ignored_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "displaystyle" | "limits" | "nolimits" | "scriptstyle" | "scriptscriptstyle" | "textstyle"
    )
}

pub(super) fn is_font_switch(cmd: &str) -> bool {
    matches!(cmd, "bf" | "cal" | "it" | "rm" | "sf" | "sl" | "tt")
}
