//! The single authoritative definition of implicitly imported JVM packages.
//!
//! Kotlin imports a fixed set of standard-library packages into every file
//! (<https://kotlinlang.org/docs/packages.html#default-imports>), and `java.lang` is
//! implicit on the JVM for both Kotlin and Java. Every resolver/completion/code-action
//! list must come from here so Strict and Lenient modes agree.

use knav_syntax::SourceLanguage;

/// `java.lang` is implicitly imported by both Kotlin and Java on the JVM.
pub(crate) const JAVA_LANG_PACKAGE: &str = "java.lang";

/// Kotlin/JVM default imports: the documented Kotlin stdlib packages plus `java.lang`.
///
/// Order is significant: Kotlin packages are preferred over `java.lang` when a simple
/// name exists in both (e.g. `String`, `Exception`), matching Kotlin's own typealiases.
pub(crate) const KOTLIN_DEFAULT_IMPORT_PACKAGES: &[&str] = &[
    "kotlin",
    "kotlin.annotation",
    "kotlin.collections",
    "kotlin.comparisons",
    "kotlin.io",
    "kotlin.ranges",
    "kotlin.sequences",
    "kotlin.text",
    "kotlin.jvm",
    JAVA_LANG_PACKAGE,
];

/// Java default imports (Kotlin stdlib packages are Kotlin-only).
pub(crate) const JAVA_DEFAULT_IMPORT_PACKAGES: &[&str] = &[JAVA_LANG_PACKAGE];

/// The implicit packages for a source language.
pub(crate) fn default_import_packages(language: SourceLanguage) -> &'static [&'static str] {
    match language {
        SourceLanguage::Kotlin => KOTLIN_DEFAULT_IMPORT_PACKAGES,
        SourceLanguage::Java => JAVA_DEFAULT_IMPORT_PACKAGES,
    }
}

/// Is `package` implicitly imported in `language`?
pub(crate) fn is_default_import_package(package: &str, language: SourceLanguage) -> bool {
    default_import_packages(language).contains(&package)
}
