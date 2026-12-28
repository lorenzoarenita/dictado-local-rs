pub mod config;
pub mod corrector;
pub mod groq;
pub mod history;
pub mod ipc;
pub mod mem_policy;
pub mod models;
pub mod paths;
pub mod user_data;

#[cfg(test)]
mod tests {
    use super::corrector::*;
    use super::history::*;
    use super::mem_policy::*;
    use super::user_data::*;

    #[test]
    fn test_remove_fillers_and_stutter() {
        assert_eq!(remove_fillers("ehh hola el el mundo emm"), "hola el mundo");
        assert_eq!(remove_fillers("mmm que que pasa"), "que pasa");
    }

    #[test]
    fn test_acceptable_and_merge_form() {
        let src = "mañana revisare el documento antes de enviarlo a la señora garcia 2026";
        let out = "Mañana revisaré el documento antes de enviarlo a la señora García 2026.";
        assert!(acceptable(src, out));
        assert_eq!(merge_form(src, out), out);

        // Si cambia cifras, se rechaza
        assert!(!acceptable("tengo 3 libros", "Tengo 4 libros."));
        // merge_form conserva la palabra original si el LLM sustituye una palabra
        let merged = merge_form("hola amigo", "Hola compañero.");
        assert_eq!(merged, "Hola amigo");
    }

    #[test]
    fn test_acceptable_smart_rejects_chatty_prefix() {
        assert!(!acceptable_smart("hola mundo", "Claro, aquí tienes: Hola mundo."));
        assert!(acceptable_smart("ehh hola mundo", "Hola mundo."));
    }

    #[test]
    fn test_dictionary_aliases_and_snippets() {
        let dict = vec![
            DictionaryEntry { term: "Parakeet".into(), alias: "para git".into() },
            DictionaryEntry { term: "Groq".into(), alias: "grok".into() },
        ];
        assert_eq!(
            apply_dictionary_aliases("probando para git con grok", &dict),
            "probando Parakeet con Groq"
        );

        let snippets = vec![
            SnippetEntry {
                trigger: "mi correo".into(),
                expansion: "ale@ejemplo.es".into(),
            },
            SnippetEntry {
                trigger: "dirección casa".into(),
                expansion: "Calle Mayor 10".into(),
            },
        ];
        assert_eq!(apply_snippets("Mi correo.", &snippets), "ale@ejemplo.es");
        assert_eq!(
            apply_snippets("Mándalo a direccion casa hoy", &snippets),
            "Mándalo a Calle Mayor 10 hoy"
        );
    }

    #[test]
    fn test_styles_and_wm_class() {
        assert_eq!(AppCategory::for_wm_class(Some("TelegramDesktop")), AppCategory::Personal);
        assert_eq!(AppCategory::for_wm_class(Some("Thunderbird")), AppCategory::Email);
        assert_eq!(AppCategory::for_wm_class(Some("gnome-terminal")), AppCategory::Work);
        assert_eq!(AppCategory::for_wm_class(Some("xed")), AppCategory::Other);
        assert_eq!(apply_local_style("Hola que tal.", WritingStyle::Casual), "Hola que tal");
        assert_eq!(apply_local_style("Hola que tal.", WritingStyle::Formal), "Hola que tal.");
    }

    #[test]
    fn test_history_sqlite_wal_and_search() {
        let dir = std::env::temp_dir().join(format!("dictado-test-{}", std::process::id()));
        let db_path = dir.join("history.sqlite3");
        let store = HistoryStore::open(&db_path).unwrap();
        store
            .add("Mañana revisaré la canción", "inserted", None, Some("Xed"), Some(2.3), Some(100.0), None)
            .unwrap();
        store
            .add("Prueba rápida de Rust", "not_inserted", Some("cambió la ventana"), Some("Firefox"), Some(1.1), Some(200.0), None)
            .unwrap();
        let (rows, more) = store.query("cancion", 10).unwrap();
        assert!(!more);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].text.contains("canción"));

        let (words, count) = store.total_word_count().unwrap();
        assert_eq!(count, 2);
        assert_eq!(words, 8);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_mem_policy() {
        let low_ram = MemSnapshot { total_mb: 8192, available_mb: 3500 };
        let dec = evaluate_policy(RamPolicy::Auto, Some(low_ram));
        assert!(!dec.keep_warm);
        assert!(dec.idle_unload_after.is_some());

        let high_ram_ok = MemSnapshot { total_mb: 30_720, available_mb: 15_000 };
        let dec2 = evaluate_policy(RamPolicy::Auto, Some(high_ram_ok));
        assert!(dec2.keep_warm);
        assert!(!dec2.unload_now);

        let high_ram_pressure = MemSnapshot { total_mb: 30_720, available_mb: 1500 };
        let dec3 = evaluate_policy(RamPolicy::Auto, Some(high_ram_pressure));
        assert!(!dec3.keep_warm);
        assert!(dec3.unload_now);
    }
}
