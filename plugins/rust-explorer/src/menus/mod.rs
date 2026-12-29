//! rust-explorer: the context menus and "open terminal here".
//! (split out of main.rs; shares its items through `super::*`).

use super::*;

mod launch;
mod nav;
pub(super) use launch::*;
pub(super) use nav::*;

/// The toolbar's New menu. `at`: the screen point under the button (None: at the pointer).
pub(super) fn new_menu(h: HWND, at: Option<POINT>) {
    unsafe {
        let m = CreatePopupMenu();
        let choices = newfile::populate(m);
        let id = menu::track_at(h, m, at);
        choices.run(h, id);
    }
}

/// `(path, folder_name)` copied from a tab context menu; `None` for virtual places (`PC`, `Home`, `Network`, Recycle Bin).
fn tab_copy_texts(dir: &Path) -> Option<(String, String)> {
    if dir.as_os_str().is_empty() || no_folder(dir) || is_bin(dir) {
        return None;
    }
    let path = dir.to_string_lossy().into_owned();
    let name = label(dir);
    Some((path, name))
}

/// Context menu opened by right-clicking tab `idx` in the tab bar.
pub(super) fn tab_context_menu(h: HWND, idx: usize) {
    let info = ST.with_borrow(|st| {
        let tab = st.tabs.get(idx)?;
        let dir = if idx == st.active && !st.dir.as_os_str().is_empty() {
            st.dir.clone()
        } else {
            tab.dir.clone()
        };
        let len = st.tabs.len();
        let has_other_unpinned = st
            .tabs
            .iter()
            .enumerate()
            .any(|(i, t)| i != idx && !t.pinned);
        Some((tab.pinned, len, has_other_unpinned, dir))
    });
    let Some((pinned, len, has_other_unpinned, dir)) = info else { return };
    let copy_texts = tab_copy_texts(&dir);
    let in_split = dual::is_in_pair(idx);
    let id = unsafe {
        let m = CreatePopupMenu();
        if pinned {
            menu::item(
                m,
                1,
                "\u{E77A}",
                t!(
                    "Открепить вкладку",
                    "Unpin tab",
                    ja: "タブのピン留めを解除",
                    pt: "Desafixar aba",
                    zh: "取消固定标签页",
                    es: "Desanclar pestaña",
                    de: "Tab lösen",
                    fr: "Désépingler l’onglet",
                    tr: "Sekmenin sabitlemesini kaldır",
                    tw: "取消釘選分頁",
                    ko: "탭 고정 해제",
                    uk: "Відкріпити вкладку",
                    ar: "إلغاء تثبيت علامة التبويب",
                    pl: "Odepnij kartę"
                ),
                false,
            );
        } else {
            menu::item(
                m,
                1,
                "\u{E718}",
                t!(
                    "Закрепить вкладку",
                    "Pin tab",
                    ja: "タブをピン留め",
                    pt: "Fixar aba",
                    zh: "固定标签页",
                    es: "Anclar pestaña",
                    de: "Tab anheften",
                    fr: "Épingler l’onglet",
                    tr: "Sekmeyi sabitle",
                    tw: "釘選分頁",
                    ko: "탭 고정",
                    uk: "Закріпити вкладку",
                    ar: "تثبيت علامة التبويب",
                    pl: "Przypnij kartę"
                ),
                false,
            );
        }
        if in_split {
            menu::item(
                m,
                2,
                "\u{E8A1}",
                t!(
                    "Разделить двойную панель",
                    "Unsplit dual pane",
                    ja: "デュアルペインを解除",
                    pt: "Desfazer painel duplo",
                    zh: "取消双窗格",
                    es: "Separar panel doble",
                    de: "Zwei-Fenster-Ansicht aufheben",
                    fr: "Séparer le double volet",
                    tr: "Çift bölmeyi ayır",
                    tw: "解除雙窗格",
                    ko: "이중 창 해제",
                    uk: "Розділити подвійну панель",
                    ar: "فصل الجزء المزدوج",
                    pl: "Rozdziel podwójny panel"
                ),
                false,
            );
        }
        menu::sep(m);
        menu::item(
            m,
            3,
            "\u{E8C8}",
            t!(
                "Дублировать вкладку",
                "Duplicate tab",
                ja: "タブを複製",
                pt: "Duplicar aba",
                zh: "复制标签页",
                es: "Duplicar pestaña",
                de: "Tab duplizieren",
                fr: "Dupliquer l’onglet",
                tr: "Sekmeyi çoğalt",
                tw: "複製分頁",
                ko: "탭 복제",
                uk: "Дублювати вкладку",
                ar: "تكرار علامة التبويب",
                pl: "Duplikuj kartę"
            ),
            false,
        );
        if len > 1 && !pinned {
            menu::item(
                m,
                4,
                "\u{E8A7}",
                t!(
                    "Открыть в новом окне",
                    "Move to new window",
                    ja: "新しいウィンドウで開く",
                    pt: "Mover para nova janela",
                    zh: "在新窗口中打开",
                    es: "Mover a una ventana nueva",
                    de: "In neuem Fenster öffnen",
                    fr: "Ouvrir dans une nouvelle fenêtre",
                    tr: "Yeni pencerede aç",
                    tw: "移至新視窗",
                    ko: "새 창에서 열기",
                    uk: "Відкрити в новому вікні",
                    ar: "نقل إلى نافذة جديدة",
                    pl: "Otwórz w nowym oknie"
                ),
                false,
            );
        }
        if copy_texts.is_some() {
            menu::sep(m);
            let copy_path_txt = format!("{}\tA", t!(
                "Копировать путь",
                "Copy path",
                ja: "パスをコピー",
                pt: "Copiar caminho",
                zh: "复制路径",
                es: "Copiar ruta",
                de: "Pfad kopieren",
                fr: "Copier le chemin",
                tr: "Yolu kopyala",
                tw: "複製路徑",
                ko: "경로 복사",
                uk: "Копіювати шлях",
                ar: "نسخ المسار",
                pl: "Kopiuj ścieżkę"
            ));
            menu::item_accel(m, 7, "\u{E71B}", &copy_path_txt, 'a');
            menu::item(
                m,
                8,
                "\u{E8B7}",
                t!(
                    "Копировать имя папки",
                    "Copy folder name",
                    ja: "フォルダー名をコピー",
                    pt: "Copiar nome da pasta",
                    zh: "复制文件夹名称",
                    es: "Copiar nombre de carpeta",
                    de: "Ordnernamen kopieren",
                    fr: "Copier le nom du dossier",
                    tr: "Klasör adını kopyala",
                    tw: "複製資料夾名稱",
                    ko: "폴더 이름 복사",
                    uk: "Копіювати назву теки",
                    ar: "نسخ اسم المجلد",
                    pl: "Kopiuj nazwę folderu"
                ),
                false,
            );
        }
        menu::sep(m);
        menu::item(
            m,
            5,
            "\u{E711}",
            t!(
                "Закрыть вкладку",
                "Close tab",
                ja: "タブを閉じる",
                pt: "Fechar aba",
                zh: "关闭标签页",
                es: "Cerrar pestaña",
                de: "Tab schließen",
                fr: "Fermer l’onglet",
                tr: "Sekmeyi kapat",
                tw: "關閉分頁",
                ko: "탭 닫기",
                uk: "Закрити вкладку",
                ar: "إغلاق علامة التبويب",
                pl: "Zamknij kartę"
            ),
            false,
        );
        if has_other_unpinned {
            menu::item(
                m,
                6,
                "\u{E8BB}",
                t!(
                    "Закрыть другие вкладки",
                    "Close other tabs",
                    ja: "他のタブをすべて閉じる",
                    pt: "Fechar outras abas",
                    zh: "关闭其他标签页",
                    es: "Cerrar otras pestañas",
                    de: "Andere Tabs schließen",
                    fr: "Fermer les autres onglets",
                    tr: "Diğer sekmeleri kapat",
                    tw: "關閉其他分頁",
                    ko: "다른 탭 닫기",
                    uk: "Закрити інші вкладки",
                    ar: "إغلاق علامات التبويب الأخرى",
                    pl: "Zamknij inne karty"
                ),
                false,
            );
        }
        menu::track_at(h, m, None)
    };
    match id {
        1 => tab_toggle_pin(h, idx),
        2 => unsafe { dual::unsplit_to(h, Some(idx)) },
        3 => tab_duplicate(h, idx),
        4 => tab_detach(h, idx),
        5 => tab_close_at(h, idx),
        6 => tab_close_others(h, idx),
        7 => if let Some((path, _)) = copy_texts && let Err(e) = sh::clip_text(h, &path) { warn(h, &e.message()); },
        8 => if let Some((_, name)) = copy_texts && let Err(e) = sh::clip_text(h, &name) { warn(h, &e.message()); },
        _ => {}
    }
}

/// Tracks a standalone Sort popup (Name / Date modified / Type / Size + Ascending / Descending) for Column View headers.
/// Returns `Some((new_col, new_asc))` when the user picks an item.
pub(crate) fn track_column_sort_menu(h: HWND, cur_col: usize, cur_asc: bool, at: Option<POINT>) -> Option<(usize, bool)> {
    let id = unsafe {
        let m = CreatePopupMenu();
        let cols = [
            (0usize, "\u{E8D2}", t!("По имени", "Name", ar: "الاسم", ja: "名前", pt: "Nome", zh: "名称", es: "Nombre", fr: "Nom", tr: "Ad", tw: "名稱", uk: "За назвою", de: "Name", pl: "Nazwa")),
            (1, "\u{E787}", t!("По дате изменения", "Date modified", ar: "تاريخ التعديل", ja: "更新日時", pt: "Data de modificação", zh: "修改日期", es: "Fecha de modificación", de: "Änderungsdatum", fr: "Date de modification", tr: "Değiştirilme tarihi", tw: "修改日期", uk: "За датою зміни", pl: "Data modyfikacji")),
            (2, "\u{E7C3}", t!("По типу", "Type", ar: "النوع", ja: "種類", pt: "Tipo", zh: "类型", es: "Tipo", de: "Typ", fr: "Type", tr: "Tür", tw: "類型", uk: "За типом", pl: "Typ")),
            (3, "\u{E9D9}", t!("По размеру", "Size", ar: "الحجم", ja: "サイズ", pt: "Tamanho", zh: "大小", es: "Tamaño", de: "Größe", fr: "Taille", tr: "Boyut", tw: "大小", uk: "За розміром", pl: "Rozmiar")),
        ];
        for (c, glyph, lbl) in cols { menu::item(m, 20 + c, glyph, lbl, cur_col == c); }
        if marks::on() {
            menu::item(m, 20 + marks::SORT_COL_MARK, "\u{E7C1}", marks::sort_label(), cur_col == marks::SORT_COL_MARK);
        }
        menu::sep(m);
        menu::item(m, 30, "\u{E74A}", t!("По возрастанию", "Ascending", ar: "تصاعدي", ja: "昇順", pt: "Crescente", zh: "升序", es: "Ascendente", de: "Aufsteigend", fr: "Croissant", tr: "Artan", tw: "遞增", uk: "За зростанням", pl: "Rosnąco"), cur_asc);
        menu::item(m, 31, "\u{E74B}", t!("По убыванию", "Descending", ar: "تنازلي", ja: "降順", pt: "Decrescente", zh: "降序", es: "Descendente", de: "Absteigend", fr: "Décroissant", tr: "Azalan", tw: "遞減", uk: "За спаданням", pl: "Malejąco"), !cur_asc);
        menu::track_at(h, m, at)
    };
    match id {
        20..=24 => Some(folders::pick_sort_col(cur_col, cur_asc, id as usize - 20)),
        30 | 31 => {
            let asc = id == 30;
            folders::set_col_asc(cur_col, asc);
            Some((cur_col, asc))
        }
        _ => None,
    }
}

/// The toolbar's Sort menu: Name / Date modified / Type / Size, Ascending / Descending, and Group by.
pub(super) fn sort_menu(h: HWND, at: Option<POINT>) {
    let dir = cur_dir();
    let searching = ui::searching();
    if this_pc(&dir) && !searching { return; }
    let in_cols = columns::is_visible();
    let id = unsafe {
        let m = CreatePopupMenu();
        let (col, asc) = (SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed));
        let cols = [
            (0usize, "\u{E8D2}", t!("По имени", "Name", ar: "الاسم", ja: "名前", pt: "Nome", zh: "名称", es: "Nombre", fr: "Nom", tr: "Ad", tw: "名稱", uk: "За назвою", de: "Name", pl: "Nazwa")),
            (1, "\u{E787}", t!("По дате изменения", "Date modified", ar: "تاريخ التعديل", ja: "更新日時", pt: "Data de modificação", zh: "修改日期", es: "Fecha de modificación", de: "Änderungsdatum", fr: "Date de modification", tr: "Değiştirilme tarihi", tw: "修改日期", uk: "За датою зміни", pl: "Data modyfikacji")),
            (2, "\u{E7C3}", t!("По типу", "Type", ar: "النوع", ja: "種類", pt: "Tipo", zh: "类型", es: "Tipo", de: "Typ", fr: "Type", tr: "Tür", tw: "類型", uk: "За типом", pl: "Typ")),
            (3, "\u{E9D9}", t!("По размеру", "Size", ar: "الحجم", ja: "サイズ", pt: "Tamanho", zh: "大小", es: "Tamaño", de: "Größe", fr: "Taille", tr: "Boyut", tw: "大小", uk: "За розміром", pl: "Rozmiar")),
        ];
        for (c, glyph, lbl) in cols { menu::item(m, 20 + c, glyph, lbl, col == c); }
        if marks::on() {
            menu::item(m, 20 + marks::SORT_COL_MARK, "\u{E7C1}", marks::sort_label(), col == marks::SORT_COL_MARK);
        }
        menu::sep(m);
        menu::item(m, 30, "\u{E74A}", t!("По возрастанию", "Ascending", ar: "تصاعدي", ja: "昇順", pt: "Crescente", zh: "升序", es: "Ascendente", de: "Aufsteigend", fr: "Croissant", tr: "Artan", tw: "遞增", uk: "За зростанням", pl: "Rosnąco"), asc);
        menu::item(m, 31, "\u{E74B}", t!("По убыванию", "Descending", ar: "تنازلي", ja: "降順", pt: "Decrescente", zh: "降序", es: "Descendente", de: "Absteigend", fr: "Décroissant", tr: "Azalan", tw: "遞減", uk: "За спаданням", pl: "Malejąco"), !asc);
        if !searching && !in_cols && !is_home(&dir) && !sh::is_portable(&dir) {
            menu::sep(m);
            let cur_group = group_by(&dir);
            let group = CreatePopupMenu();
            menu::item(group, 40, "\u{E711}", t!("Нет", "None", ar: "بلا", ja: "なし", pt: "Nenhum", zh: "无", es: "Ninguno", de: "Kein", fr: "Aucun", tr: "Yok", tw: "無", ko: "없음", uk: "Немає", pl: "Brak"), cur_group.is_none());
            menu::item(group, 41, "\u{E81C}", t!("Дата", "Date", ar: "التاريخ", ja: "日付", pt: "Data", zh: "日期", es: "Fecha", de: "Datum", fr: "Date", tr: "Tarih", tw: "日期", ko: "날짜", uk: "Дата", pl: "Data"), cur_group == Some(Group::Date));
            menu::item(group, 42, "\u{E7C3}", t!("Тип", "Type", ar: "النوع", ja: "種類", pt: "Tipo", zh: "类型", es: "Tipo", de: "Typ", fr: "Type", tr: "Tür", tw: "類型", ko: "유형", uk: "Тип", pl: "Typ"), cur_group == Some(Group::Type));
            menu::submenu(m, "\u{E8FD}", t!("Группировка", "Group by", ar: "تجميع حسب", ja: "グループ化", pt: "Agrupar por", zh: "分组依据", es: "Agrupar por", de: "Gruppieren nach", fr: "Regrouper par", tr: "Gruplandırma ölçütü", tw: "分組依據", ko: "그룹화 기준", uk: "Групування", pl: "Grupuj według"), group);
        }
        menu::track_at(h, m, at)
    };
    match id {
        20..=24 | 30 | 31 if searching => {
            let (col, asc) = if id < 30 {
                folders::pick_sort_col(SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed), id as usize - 20)
            } else {
                let col = SORT_COL.load(Relaxed);
                let asc = id == 30;
                folders::set_col_asc(col, asc);
                (col, asc)
            };
            sort_column(h, ST.with_borrow(|st| st.list), col, asc);
        }
        20..=24 if in_cols => {
            let (col, asc) = folders::pick_sort_col(SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed), id as usize - 20);
            columns::sort_active_column(h, col, asc);
        }
        30 | 31 if in_cols => {
            let col = SORT_COL.load(Relaxed);
            let asc = id == 30;
            folders::set_col_asc(col, asc);
            columns::sort_active_column(h, col, asc);
        }
        20..=24 => {
            let (col, asc) = folders::pick_sort_col(SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed), id as usize - 20);
            SORT_COL.store(col, Relaxed);
            SORT_ASC.store(asc, Relaxed);
            folders::remember_sort(h, &dir);
            reload_kept(h);
            if col == 3 { calc_dir_folder_sizes(h, true, None); }
        }
        30 | 31 => {
            let asc = id == 30;
            folders::set_col_asc(SORT_COL.load(Relaxed), asc);
            SORT_ASC.store(asc, Relaxed);
            folders::remember_sort(h, &dir);
            reload_kept(h);
        }
        40..=42 => {
            let target = match id { 41 => Some(Group::Date), 42 => Some(Group::Type), _ => None };
            set_group(&dir, target);
            reload_kept(h);
        }
        _ => {}
    }
}

/// The menu for rows inside a zip. They are no shell items, so this is a small menu of our own.
pub(super) fn zip_menu(h: HWND, paths: &[PathBuf], at: Option<POINT>) {
    let id = unsafe {
        let m = CreatePopupMenu();
        let items = [
            (1usize, "\u{E8E5}", t!("Открыть", "Open", ja: "開く", pt: "Abrir", zh: "打开", es: "Abrir", de: "Öffnen", fr: "Ouvrir", tr: "Aç", tw: "開啟", ko: "열기", uk: "Відкрити", ar: "فتح", pl: "Otwórz")),
            (2, "\u{E8C8}", t!("Копировать", "Copy", ja: "コピー", pt: "Copiar", zh: "复制", es: "Copiar", de: "Kopieren", fr: "Copier", tr: "Kopyala", tw: "複製", uk: "Копіювати", ar: "نسخ", pl: "Kopiuj")),
            (3, "\u{E896}", t!("Извлечь сюда", "Extract here", ja: "ここに展開", pt: "Extrair aqui", zh: "解压到此处", es: "Extraer aquí", de: "Hier entpacken", fr: "Extraire ici", tr: "Buraya çıkar", tw: "解壓縮至此處", uk: "Розпакувати сюди", ar: "استخراج هنا", pl: "Wyodrębnij tutaj")),
        ];
        for (i, glyph, label) in items { menu::item(m, i, glyph, label, false); }
        menu::track_at(h, m, at)
    };
    let Some((arc, names)) = zip_names(paths) else { return };
    match id {
        1 => if let [p] = paths {
            let is_dir = ST.with_borrow(|st| st.rows.iter().any(|r| r.dir && crate::exact::row_path(&st.dir, &r.name) == *p));
            unsafe { activate(h, p.clone(), is_dir) };
        },
        2 => copy_paths(h, paths, false),
        3 => {
            // next to the archive, in a new folder named after it
            let (Some(parent), Some(stem)) = (arc.parent(), arc.file_stem()) else { return };
            let out = jobs::free_name(parent, &stem.to_string_lossy(), true);
            jobs::extract_names(h as isize, arc, names, out);
        }
        _ => {}
    }
}


/// The short menu for the selection: WinRust's own, so it shows at once. `extra` = the items the long menu has on top,
/// their labels are reused here. Returns `(picked_id, share_entries)` (id 0: none).
pub(super) fn quick_menu(h: HWND, paths: &[PathBuf], extra: &[(u32, &str)], gdrive_items: &[gdrive::menu::OfflineMenuItem], shortcut: bool, at: Option<POINT>) -> (u32, Vec<share::ShareEntry>) {
    let single = paths.len() == 1;
    unsafe {
        let m = CreatePopupMenu();
        let mut bitmaps = Vec::new();
        let add = |id: u32, glyph: &'static str, label: &str| menu::item(m, id as usize, glyph, label, false);
        let reuse = |id: u32, glyph: &'static str| if let Some(&(_, label)) = extra.iter().find(|e| e.0 == id) { add(id, glyph, label) };
        if paths.len() <= MOST || paths.iter().all(|p| p.is_file()) {
            add(MENU_OPEN, "\u{E8E5}", open_label());
        }
        // the short menu lacked what Windows' own offers on programs and scripts (#1376)
        let link_tgt = if single { link_target(&paths[0]) } else { None };
        if let [p] = paths {
            let (run, edit) = script_verbs(p);
            let run = run || link_tgt.as_deref().is_some_and(|t| t.is_file() && script_verbs(t).0);
            if run && p.is_file() {
                add(MENU_RUNAS, "\u{E7EF}", t!("Запуск от имени администратора", "Run as administrator", ar: "تشغيل كمسؤول", ja: "管理者として実行", pt: "Executar como administrador", zh: "以管理员身份运行", es: "Ejecutar como administrador", de: "Als Administrator ausführen", fr: "Exécuter en tant qu’administrateur", tr: "Yönetici olarak çalıştır", tw: "以系統管理員身分執行", ko: "관리자 권한으로 실행", uk: "Запуск від імені адміністратора", pl: "Uruchom jako administrator"));
            }
            if edit && p.is_file() {
                add(MENU_EDIT, "\u{E70F}", t!("Изменить", "Edit", ar: "تحرير", ja: "編集", pt: "Editar", zh: "编辑", es: "Editar", de: "Bearbeiten", fr: "Modifier", tr: "Düzenle", tw: "編輯", ko: "편집", uk: "Змінити", pl: "Edytuj"));
            }
            if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ps1")) {
                add(MENU_PS_RUN, "\u{E756}", t!("Выполнить с помощью PowerShell", "Run with PowerShell", ar: "تشغيل باستخدام PowerShell", ja: "PowerShell で実行", pt: "Executar com o PowerShell", zh: "使用 PowerShell 运行", cs: "Spustit pomocí PowerShellu", es: "Ejecutar con PowerShell", de: "Mit PowerShell ausführen", fr: "Exécuter avec PowerShell", tr: "PowerShell ile çalıştır", tw: "用 PowerShell 執行", ko: "PowerShell에서 실행", uk: "Запустити з PowerShell", pl: "Uruchom w programie PowerShell"));
            }
        }
        reuse(MENU_OPEN_TAB, "\u{E8A7}");
        if single && paths[0].is_file() {
            add(MENU_OPEN_WITH, "\u{E7AC}", t!("Открыть с помощью…", "Open with…", ar: "فتح باستخدام…", pt: "Abrir com…", zh: "打开方式…", es: "Abrir con…", de: "Öffnen mit…", fr: "Ouvrir avec…", tw: "開啟檔案…", uk: "Відкрити за допомогою…", pl: "Otwórz za pomocą…"));
        }
        reuse(MENU_WALLPAPER, "\u{E7F4}");
        for i in 0..WALLPAPER_SCREENS as u32 { reuse(MENU_WALLPAPER_SCREEN + i, "\u{E7F4}"); }
        if link_tgt.is_some() {
            add(MENU_LOCATION, "\u{E838}", t!("Открыть расположение файла", "Open file location", ar: "فتح موقع الملف", ja: "ファイルの場所を開く", pt: "Abrir local do arquivo", zh: "打开文件所在的位置", es: "Abrir ubicación del archivo", de: "Dateispeicherort öffnen", fr: "Ouvrir l’emplacement du fichier", tw: "開啟檔案位置", uk: "Відкрити розташування файлу", pl: "Otwórz lokalizację pliku"));
        }
        reuse(MENU_JUNCTION_TARGET, "\u{E838}");
        if !gdrive_items.is_empty() {
            menu::sep(m);
            let icon_px = ui::sc(16).max(16);
            for (idx, item) in gdrive_items.iter().enumerate() {
                let id = MENU_GDRIVE_BASE + idx as u32;
                if id > MENU_GDRIVE_MAX { break; }
                let bmp = gdrive::icons::menu_bitmap(item.badge, icon_px);
                if bmp.is_null() {
                    let glyph = if item.badge == gdrive::GDriveState::Offline { "\u{E73E}" } else { "\u{E753}" };
                    if item.disabled {
                        menu::item_off(m, id as usize, glyph, &item.label);
                    } else {
                        menu::item(m, id as usize, glyph, &item.label, item.checked);
                    }
                } else {
                    menu::item_icon_state(m, id as usize, &item.label, bmp, item.checked, item.disabled);
                    bitmaps.push(bmp);
                }
            }
        }
        menu::sep(m);
        add(MENU_CUT, "\u{E8C6}", t!("Вырезать", "Cut", ar: "قص", ja: "切り取り", pt: "Recortar", zh: "剪切", es: "Cortar", de: "Ausschneiden", fr: "Couper", tw: "剪下", uk: "Вирізати", pl: "Wytnij"));
        add(MENU_COPY, "\u{E8C8}", t!("Копировать", "Copy", ar: "نسخ", ja: "コピー", pt: "Copiar", zh: "复制", es: "Copiar", de: "Kopieren", fr: "Copier", tr: "Kopyala", tw: "複製", uk: "Копіювати", pl: "Kopiuj"));
        menu::item_accel(m, MENU_COPY_PATH as usize, "\u{E71B}", &format!("{}\tA", copy_path_label()), 'a');
        let share_entries = share::append_submenu(m, paths);
        if shortcut {
            add(MENU_SHORTCUT, "\u{E71B}", create_shortcut_label()); // Windows' own is in the long menu only (#1888)
            add(MENU_SHORTCUT_DESKTOP, "\u{E71B}", send_to_desktop_label());
        }
        reuse(MENU_RENAME, "\u{E8AC}");
        add(MENU_DELETE, "\u{E74D}", t!("Удалить", "Delete", ar: "حذف", ja: "削除", pt: "Excluir", zh: "删除", es: "Eliminar", de: "Löschen", fr: "Supprimer", tr: "Sil", tw: "刪除", uk: "Видалити", pl: "Usuń"));
        menu::sep(m);
        reuse(MENU_EXTRACT, "\u{E896}");
        reuse(MENU_ZIP, "\u{E8B7}");
        reuse(if extra.iter().any(|e| e.0 == MENU_TERM) { MENU_TERM } else { MENU_CMD }, "\u{E756}");
        reuse(MENU_CODE, "\u{E943}");
        reuse(MENU_PIN, "\u{E718}");
        reuse(MENU_START_PIN, "\u{E718}");
        let _spots = extra.iter().any(|e| e.0 == MENU_LABEL).then(|| labels::append(m, &paths[0]));
        menu::sep(m);
        reuse(MENU_CALC_SIZE, "\u{E9D9}");
        reuse(MENU_CHECKSUM, "\u{E928}");
        add(MENU_PROPERTIES, "\u{E946}", properties_label());
        add(MENU_MORE, "\u{E712}", more_label());
        let picked = menu::track_at(h, m, at) as u32;
        for bmp in bitmaps { windows_sys::Win32::Graphics::Gdi::DeleteObject(bmp as _); }
        (picked, share_entries)
    }
}

pub(super) fn rename_label() -> &'static str { t!("Переименовать", "Rename", ar: "إعادة تسمية", ja: "名前の変更", pt: "Renomear", zh: "重命名", es: "Cambiar nombre", de: "Umbenennen", fr: "Renommer", tr: "Yeniden adlandır", tw: "重新命名", ko: "이름 바꾸기", uk: "Перейменувати", pl: "Zmień nazwę") }

/// WinRust's own Start pins cover shortcut and program entries; the bar reloads its list when Start opens.
fn is_start_pin_candidate(path: &Path) -> bool {
    path.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk") || e.eq_ignore_ascii_case("exe"))
}

fn start_pin_label(path: &Path) -> &'static str {
    if start_pins::is_pinned(path) {
        t!("Открепить от меню «Пуск»", "Unpin from Start", ar: "إلغاء التثبيت من قائمة ابدأ", ja: "スタートからピン留めを解除", pt: "Desafixar do Iniciar", zh: "从开始菜单取消固定", es: "Desanclar de Inicio", de: "Vom Start lösen", fr: "Désépingler de Démarrer", tr: "Başlat'tan kaldır", tw: "從開始選單取消釘選", uk: "Відкріпити від «Пуску»", pl: "Odepnij od Start")
    } else {
        t!("Закрепить в меню «Пуск»", "Pin to Start", ar: "التثبيت في قائمة ابدأ", ja: "スタートにピン留め", pt: "Fixar no Iniciar", zh: "固定到开始菜单", es: "Anclar a Inicio", de: "An Start anheften", fr: "Épingler à Démarrer", tr: "Başlat'a sabitle", tw: "釘選到開始選單", uk: "Закріпити в «Пуску»", pl: "Przypnij do Start")
    }
}

/// The switch in the folder menu and in the desktop's View menu (#1425).
pub(super) fn full_menu_label() -> &'static str {
    t!("Полное меню Windows по правому щелчку", "Show the full Windows menu on right-click", ar: "إظهار قائمة Windows الكاملة عند النقر بزر الماوس الأيمن", ja: "右クリックで Windows の完全なメニューを表示", pt: "Mostrar o menu completo do Windows ao clicar com o botão direito", zh: "右键单击时显示完整的 Windows 菜单", es: "Mostrar el menú completo de Windows al hacer clic derecho", de: "Beim Rechtsklick das vollständige Windows-Menü anzeigen", fr: "Afficher le menu Windows complet au clic droit", tr: "Sağ tıklamada tam Windows menüsünü göster", tw: "按一下滑鼠右鍵時顯示完整的 Windows 功能表", ko: "마우스 오른쪽 단추를 클릭하면 전체 Windows 메뉴 표시", uk: "Повне меню Windows за правим клацанням", pl: "Pokazuj pełne menu Windows po kliknięciu prawym przyciskiem")
}

/// (offers "Run as administrator", offers "Edit"), by extension: the types Windows registers those verbs for.
fn script_verbs(path: &Path) -> (bool, bool) {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let script = matches!(ext.as_str(), "bat" | "cmd" | "ps1");
    (matches!(ext.as_str(), "bat" | "cmd" | "exe" | "msc"), script)
}

fn run_verb(h: HWND, path: &Path, verb: &str) {
    let (f, v) = (w(&path.to_string_lossy()), w(verb));
    let dir = path.parent().map(|d| w(&d.to_string_lossy()));
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    if is_lnk(path) { sei.fMask = SEE_MASK_INVOKEIDLIST; } // resolve shell-link context verbs
    sei.hwnd = h;
    sei.lpVerb = v.as_ptr(); sei.lpFile = f.as_ptr(); sei.nShow = SW_SHOWNORMAL;
    sei.lpDirectory = dir.as_ref().map_or(ptr::null(), |d| d.as_ptr());
    unsafe { ShellExecuteExW(&mut sei) }; // failures and a refused UAC prompt are reported by the Shell itself
}

/// The folder `item` is worked on in. A search hit lies anywhere, not in `dir`, the folder the search started from. Elsewhere it
/// stays `dir`: the desktop also shows the public desktop's items, whose own folder needs an administrator.
fn item_folder<'a>(dir: &'a Path, item: &'a Path, searching: bool) -> &'a Path {
    if searching { item.parent().unwrap_or(dir) } else { dir }
}

#[cfg(test)]
#[test]
fn tab_copy_texts_returns_path_and_folder_name_only_for_real_folders() {
    assert_eq!(
        tab_copy_texts(Path::new(r"C:\Users\example\Pictures")),
        Some((r"C:\Users\example\Pictures".into(), "Pictures".into()))
    );
    assert_eq!(
        tab_copy_texts(Path::new(r"F:\Projects\IS3_BAT")),
        Some((r"F:\Projects\IS3_BAT".into(), "IS3_BAT".into()))
    );
    assert_eq!(
        tab_copy_texts(Path::new(r"C:\")),
        Some((r"C:\".into(), r"C:\".into()))
    );
    assert_eq!(
        tab_copy_texts(Path::new(r"\\server\share\sub")),
        Some((r"\\server\share\sub".into(), "sub".into()))
    );
    assert_eq!(tab_copy_texts(Path::new(THIS_PC)), None);
    assert_eq!(tab_copy_texts(Path::new(HOME)), None);
    assert_eq!(tab_copy_texts(Path::new(NETWORK)), None);
    assert_eq!(tab_copy_texts(Path::new(BIN)), None);
}

#[cfg(test)]
#[test]
fn a_search_hit_is_worked_on_in_its_own_folder() {
    let (root, hit) = (Path::new(r"C:\"), Path::new(r"C:\Users\me\Downloads\photos.zip"));
    assert_eq!(item_folder(root, hit, true), Path::new(r"C:\Users\me\Downloads"));
    assert_eq!(item_folder(Path::new(THIS_PC), hit, true), Path::new(r"C:\Users\me\Downloads"));
    let (desktop, public) = (Path::new(r"C:\Users\me\Desktop"), Path::new(r"C:\Users\Public\Desktop\tool.zip"));
    assert_eq!(item_folder(desktop, public, false), desktop);
}

/// The menu for the selection: the short one first, the shell's own behind "Show more options".
pub(super) fn item_menu(h: HWND, dir: &Path, paths: &[PathBuf], at: Option<POINT>) {
    if zipx::split_zip(dir).is_some() { return zip_menu(h, paths, at); }
    let screens = match paths { [p] if is_wallpaper_image(p) => screen_wallpaper_items(), _ => Vec::new() };
    let mut extra = vec![
        (MENU_CMD, cmd_label()),
        (MENU_ZIP, t!("Сжать в ZIP", "Compress to ZIP", ar: "ضغط إلى ZIP", ja: "ZIP に圧縮", pt: "Compactar em ZIP", zh: "压缩为 ZIP", es: "Comprimir en ZIP", de: "In ZIP-Datei komprimieren", fr: "Compresser en ZIP", tr: "ZIP olarak sıkıştır", tw: "壓縮為 ZIP", uk: "Стиснути в ZIP", pl: "Kompresuj do ZIP")),
    ];
    if can_make_shortcuts(paths, dir) { extra.insert(0, (MENU_SHORTCUT_DESKTOP, send_to_desktop_label())); }
    if !desk() && matches!(paths, [p] if p.is_dir() || (is_lnk(p) && link_target(p).is_some_and(|t| t.is_dir()))) {
        extra.insert(0, (MENU_OPEN_TAB, open_tab_label()));
    }
    if matches!(paths, [p] if p.is_dir() && junction::read_target(p).is_some()) {
        extra.insert(0, (MENU_JUNCTION_TARGET, junction::open_target_label()));
    }
    if !paths.is_empty() && code().is_some() && (paths.len() == 1 || paths.iter().all(|p| p.is_file())) {
        extra.insert(1, (MENU_CODE, code_label()));
    }
    let searching = ui::searching();
    let own = paths.first().map_or(dir, |p| item_folder(dir, p, searching));
    let here = match paths { [p] if p.is_dir() => p.as_path(), _ => own };
    if console_dir(here) {
        if wt().is_some() { extra.insert(1, (MENU_TERM, term_label())); }
        extra.splice(1..1, [(MENU_CMD_ADMIN, cmd_admin_label()), (MENU_PS_ADMIN, ps_admin_label())]);
    } else {
        extra.retain(|(id, _)| *id != MENU_CMD);
    }
    if paths.iter().all(|p| p.is_file() && jobs::is_archive(p)) {
        extra.insert(0, (MENU_EXTRACT, t!("Извлечь сюда", "Extract here", ar: "استخراج هنا", ja: "ここに展開", pt: "Extrair aqui", zh: "解压到此处", es: "Extraer aquí", de: "Hier entpacken", fr: "Extraire ici", tr: "Buraya çıkar", tw: "解壓縮至此處", uk: "Розпакувати сюди", pl: "Wyodrębnij tutaj")));
    }
    // the shell menu has no Rename here (it needs the shell's own folder view to answer it): the same command as F2
    if !paths.is_empty() { extra.push((MENU_RENAME, rename_label())); }
    // the shell's "Set as desktop background" needs Explorer's own verb handler (#571)
    if let [p] = paths { if is_wallpaper_image(p) { extra.push((MENU_WALLPAPER, t!("Сделать фоновым изображением рабочего стола", "Set as desktop background", ja: "デスクトップの背景に設定", pt: "Definir como plano de fundo da área de trabalho", zh: "设置为桌面背景", es: "Establecer como fondo de escritorio", de: "Als Desktophintergrund festlegen", fr: "Choisir comme arrière-plan du Bureau", tr: "Masaüstü arka planı olarak ayarla", tw: "設定為桌面背景", uk: "Зробити фоновим зображенням робочого стола", ar: "تعيين كخلفية لسطح المكتب", pl: "Ustaw jako tło pulpitu"))); } }
    extra.extend(screens.iter().map(|(id, label)| (*id, label.as_str())));
    let pin = match paths { [path] => ui::pin_action(path), _ => None };
    if let Some(action) = pin { extra.push((MENU_PIN, action.label())); }
    if let [path] = paths { if is_start_pin_candidate(path) { extra.push((MENU_START_PIN, start_pin_label(path))); } }
    if matches!(paths, [p] if p.is_dir()) { extra.push((MENU_LABEL, labels::menu_label())); }
    if can_calc_folder_sizes(dir) && ST.with_borrow(|st| !folder_names_for(dir, &st.rows, paths).is_empty()) {
        extra.push((MENU_CALC_SIZE, calc_size_label()));
    }
    if matches!(paths, [p] if p.is_file()) { extra.push((MENU_CHECKSUM, checksum::label())); }
    let extra = if paths.iter().any(sh::is_portable) { &[][..] } else { &extra[..] };
    // where the click was: the long menu opens at the same spot as the short one
    let at = at.or_else(|| unsafe {
        let mut pt: POINT = std::mem::zeroed();
        GetCursorPos(&mut pt);
        Some(pt)
    });
    // Windows' menu waits for every extension before it shows. It comes first only when there is nothing of ours to offer
    // (a phone, a running job), with Shift, which asks for its extended verbs, or when the user prefers it (#1425).
    let picked = if extra.is_empty() || unsafe { GetKeyState(0x10) } < 0 || full_menu_marker().exists() {
        sh::show(h, paths, extra, at, true)
    } else {
        let gdrive_session = gdrive::menu::GDriveMenuSession::query(paths);
        let gdrive_items = gdrive_session.as_ref().map_or(&[][..], gdrive::menu::GDriveMenuSession::items);
        let (id, share_entries) = quick_menu(h, paths, extra, gdrive_items, can_make_shortcuts(paths, dir), at);
        match id {
            0 => return,
            MENU_MORE => {
                drop(gdrive_session);
                sh::show(h, paths, extra, at, true)
            }
            id if (MENU_GDRIVE_BASE..=MENU_GDRIVE_MAX).contains(&id) => {
                if let Some(session) = gdrive_session
                    && session.invoke(h, (id - MENU_GDRIVE_BASE) as usize, at.unwrap_or_default())
                {
                    gdrive::after_toggle(h, paths);
                }
                return;
            }
            id if share::is_share_id(id) => {
                drop(gdrive_session);
                share::execute(h, id, &share_entries, paths);
                return;
            }
            id => {
                drop(gdrive_session);
                Ok(sh::MenuChoice::Custom(id))
            }
        }
    };
    match picked {
        Ok(sh::MenuChoice::Custom(MENU_OPEN)) => unsafe { open_all(h, paths.iter().map(|p| (p.clone(), p.is_dir())).collect(), false) },
        Ok(sh::MenuChoice::Custom(MENU_OPEN_TAB)) => if let [p] = paths {
            let target = if p.is_dir() { Some(p.clone()) } else if is_lnk(p) { link_target(p).filter(|t| t.is_dir()) } else { None };
            if let Some(d) = target { tab_open(d); }
        },
        Ok(sh::MenuChoice::Custom(MENU_OPEN_WITH)) => openwith::open_with(h, &paths[0]),
        Ok(sh::MenuChoice::Custom(MENU_RUNAS)) => crate::actions::run_admin(h, &paths[0], None),
        Ok(sh::MenuChoice::Custom(MENU_EDIT)) => run_verb(h, &paths[0], "edit"),
        Ok(sh::MenuChoice::Custom(MENU_PS_RUN)) => run_verb(h, &paths[0], "Windows.PowerShell.Run"),
        Ok(sh::MenuChoice::Custom(id @ (MENU_CUT | MENU_COPY))) => {
            if let Err(e) = sh::clip_set(h, paths, id == MENU_CUT) { warn(h, &e.message()); }
            else { unsafe { clipcue::refresh(); } }
        }
        Ok(sh::MenuChoice::Custom(MENU_COPY_PATH)) => if let Err(e) = sh::clip_text(h, &path_text(paths)) { warn(h, &e.message()) },
        Ok(sh::MenuChoice::Custom(MENU_DELETE)) | Ok(sh::MenuChoice::Delete) => {
            delete_in_background(h, paths);
        }
        Ok(sh::MenuChoice::Paste) => {
            let target = match sh::paste_target(dir, paths) { Ok(p) => p, Err(e) => return warn(h, &e.message()) };
            paste_here(h, &target.to_owned());
        }
        Ok(sh::MenuChoice::Shell { mutates }) => {
            if mutates { record_unsupported(); }
            if paths.iter().any(|p| gdrive::is_gdrive_path(p)) { gdrive::after_toggle(h, paths); }
            after_job(h);
        }
        Ok(sh::MenuChoice::Custom(MENU_LOCATION)) => if let Some(t) = link_target(&paths[0]) { show_in_folder(&t) },
        Ok(sh::MenuChoice::Custom(MENU_JUNCTION_TARGET)) => if let Some(t) = junction::read_target(&paths[0]) {
            if t.exists() {
                if desk() {
                    show_in_folder(&t);
                } else {
                    go(h, t);
                }
            } else {
                warn(h, &junction::broken_target_msg(&t));
            }
        },
        Ok(sh::MenuChoice::Custom(MENU_CALC_SIZE)) => {
            let items = ST.with_borrow(|st| folder_names_for(dir, &st.rows, paths));
            if !items.is_empty() { folder_sizes(h, dir.to_path_buf(), items, None); }
        }
        Ok(sh::MenuChoice::Custom(MENU_CHECKSUM)) => checksum::start(paths[0].clone()),
        Ok(sh::MenuChoice::Custom(MENU_SHORTCUT)) => {
            let made = make_shortcuts(h, paths, dir);
            reload_then(h, move || if !desk() && !made.is_empty() { unsafe { select_paths(&made) } });
        }
        Ok(sh::MenuChoice::Custom(MENU_SHORTCUT_DESKTOP)) => shortcuts_on_desktop(h, paths),
        Ok(sh::MenuChoice::Custom(MENU_PROPERTIES)) => properties_many(h, paths),
        Ok(sh::MenuChoice::Custom(MENU_WALLPAPER)) => set_wallpaper(h, &paths[0]),
        Ok(sh::MenuChoice::Custom(id)) if screens.iter().any(|s| s.0 == id) => set_screen_wallpaper(h, (id - MENU_WALLPAPER_SCREEN) as usize, &paths[0]),
        Ok(sh::MenuChoice::Custom(MENU_CMD)) => open_cmd(here),
        Ok(sh::MenuChoice::Custom(MENU_TERM)) => open_term(h, here),
        Ok(sh::MenuChoice::Custom(MENU_CMD_ADMIN)) => open_admin(h, here, false),
        Ok(sh::MenuChoice::Custom(MENU_PS_ADMIN)) => open_admin(h, here, true),
        Ok(sh::MenuChoice::Custom(MENU_CODE)) => open_code(h, paths),
        Ok(sh::MenuChoice::Custom(MENU_PIN)) => { if let Some(action) = pin { edit_pin(h, &paths[0], action); } }
        Ok(sh::MenuChoice::Custom(MENU_START_PIN)) => {
            if let Err(e) = start_pins::toggle(&paths[0]) { warn(h, &e); }
        }
        Ok(sh::MenuChoice::Custom(MENU_LABEL)) => labels::ask(h, &paths[0], at),
        Ok(sh::MenuChoice::Custom(id)) if labels::is_color(id) => labels::pick(h, &paths[0], id),
        Ok(sh::MenuChoice::Custom(MENU_RENAME)) | Ok(sh::MenuChoice::Rename) => batch_rename::start(h),
        Ok(sh::MenuChoice::Custom(MENU_ZIP)) => {
            let base = if paths.len() == 1 { (if paths[0].is_dir() { paths[0].file_name() } else { paths[0].file_stem() }).unwrap_or_default().to_string_lossy().into_owned() } else { own.file_name().map_or("Archive".into(), |n| n.to_string_lossy().into_owned()) };
            let dest = jobs::free_name(own, &format!("{base}.zip"), false);
            jobs::zip(h as isize, paths.to_vec(), dest);
        }
        Ok(sh::MenuChoice::Custom(MENU_EXTRACT)) => _ = jobs::extract(h as isize, paths.iter().map(|p| (p.clone(), item_folder(dir, p, searching).to_path_buf())).collect()),
        Ok(sh::MenuChoice::Dismissed) | Err(_) => {} // keep the selection when no command ran
        _ => after_job(h),
    }
}

