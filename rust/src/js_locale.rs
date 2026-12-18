use std::{cmp::Ordering, sync::OnceLock};

use icu_collator::{Collator, CollatorBorrowed};
use icu_locale_core::Locale;

pub fn compare(left: &str, right: &str) -> Ordering {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    COLLATOR
        .get_or_init(|| {
            let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
                .into_iter()
                .find_map(|name| std::env::var(name).ok())
                .and_then(|setting| {
                    let tag = setting.split(['.', '@']).next()?;
                    tag.replace('_', "-").parse::<Locale>().ok()
                })
                .unwrap_or(icu_locale_core::locale!("en-US"));
            Collator::try_new(locale.into(), Default::default())
                .or_else(|_| Collator::try_new(Default::default(), Default::default()))
                .expect("compiled collation data must include the root locale")
        })
        .compare(left, right)
}
