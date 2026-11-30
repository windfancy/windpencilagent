//! token 估算：给"上下文占用"一个数量级正确的数字，不追求精确。
//!
//! 为什么不接真 tokenizer：每个 provider/模型的分词器都不同，把某一个的分词器
//! 塞进内核等于让内核认识具体模型。这里只做"中文字符按 2、ASCII 按 1/4"的粗估，
//! 与旧实现（`agent_core::estimate_text_tokens`）保持同一口径——否则同一个会话
//! 在新旧链路上会显示两个占用百分比，用户只会以为哪边算错了。
//!
//! 用途仅限 UI 进度条与预算提示；**不要**拿它做计费。

/// 估算一段文本的 token 数。
pub fn estimate(text: &str) -> usize {
    let mut cjk = 0usize;
    let mut ascii = 0usize;
    for c in text.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            cjk += 1;
        }
    }
    cjk * 2 + ascii.div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_zero() {
        assert_eq!(estimate(""), 0);
    }

    #[test]
    fn ascii_is_quarter_rounded_up() {
        assert_eq!(estimate("abcd"), 1);
        assert_eq!(estimate("abcde"), 2);
    }

    #[test]
    fn cjk_counts_two_per_char() {
        assert_eq!(estimate("中文"), 4);
    }

    #[test]
    fn mixed_text_adds_both_parts() {
        // 2 个汉字 = 4；"ok" = 1 ⇒ 5
        assert_eq!(estimate("中文ok"), 5);
    }
}
