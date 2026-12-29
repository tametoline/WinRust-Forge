//! Candidate collection, deduplication, and fuzzy/substring ranking for the `Ctrl+K` Quick Jump Command Palette.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use crate::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CmdId {
    NewTab,
    ToggleFilterBar,
    OpenHistory,
    ToggleMarks,
    ToggleHidden,
    ViewDetails,
    ViewColumns,
    ViewLargeIcons,
    ViewMediumIcons,
    ViewExtraLargeIcons,
    ToggleDetailsPane,
    UnsplitDual,
    OpenTerminal,
    NewFolder,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PaletteKind {
    Tab(usize),
    Favorite(PathBuf, u32),
    QuickAccess(PathBuf),
    Subfolder(PathBuf),
    Frequent(PathBuf),
    Command(CmdId),
}

impl PaletteKind {
    pub(crate) fn is_command(&self) -> bool {
        matches!(self, Self::Command(_))
    }

    pub(crate) fn badge_label(&self) -> &'static str {
        match self {
            Self::Tab(_) => t!("Вкладка", "Tab", ar: "علامة تبويب", ja: "タブ", pt: "Aba", zh: "标签页", cs: "Karta", es: "Pestaña", de: "Tab", fr: "Onglet", tr: "Sekme", tw: "分頁", ko: "탭", uk: "Вкладка", pl: "Karta"),
            Self::Favorite(_, _) => t!("Избранное", "Favorite", ar: "المفضلة", ja: "お気に入り", pt: "Favorito", zh: "收藏", cs: "Oblíbené", es: "Favorito", de: "Favorit", fr: "Favori", tr: "Favori", tw: "我的最愛", ko: "즐겨찾기", uk: "Обране", pl: "Ulubione"),
            Self::QuickAccess(_) => t!("Быстрый доступ", "Quick access", ar: "الوصول السريع", ja: "クイック", pt: "Acesso rápido", zh: "快速访问", cs: "Rychlý přístup", es: "Acceso rápido", de: "Schnellzugriff", fr: "Accès rapide", tr: "Hızlı erişim", tw: "快速存取", ko: "빠른 액세스", uk: "Швидкий доступ", pl: "Szybki dostęp"),
            Self::Subfolder(_) => t!("В папке", "Subfolder", ar: "مجلد فرعي", ja: "この中", pt: "Subpasta", zh: "子文件夹", cs: "Podsložka", es: "Subcarpeta", de: "Unterordner", fr: "Sous-dossier", tr: "Alt klasör", tw: "子資料夾", ko: "하위 폴더", uk: "Підтека", pl: "Podfolder"),
            Self::Frequent(_) => t!("Частые", "Frequent", ar: "متكررة", ja: "よく使う", pt: "Frequente", zh: "常用", cs: "Časté", es: "Frecuente", de: "Häufig", fr: "Fréquent", tr: "Sık kullanılan", tw: "常用", ko: "자주 사용", uk: "Часті", pl: "Częste"),
            Self::Command(_) => t!("Команда", "Command", ar: "أمر", ja: "コマンド", pt: "Comando", zh: "命令", cs: "Příkaz", es: "Comando", de: "Befehl", fr: "Commande", tr: "Komut", tw: "命令", ko: "명령", uk: "Команда", pl: "Polecenie"),
        }
    }

    pub(crate) fn glyph(&self) -> &'static str {
        match self {
            Self::Tab(_) => "\u{E737}",
            Self::Favorite(_, _) => "\u{E735}",
            Self::QuickAccess(p) if this_pc(p) => "\u{E7F4}",
            Self::QuickAccess(p) if is_home(p) => "\u{E80F}",
            Self::QuickAccess(p) if is_bin(p) => "\u{E74D}",
            Self::QuickAccess(_) => "\u{E718}",
            Self::Subfolder(_) => "\u{E8B7}",
            Self::Frequent(_) => "\u{E81C}",
            Self::Command(cmd) => match cmd {
                CmdId::NewTab => "\u{E710}",
                CmdId::ToggleFilterBar => "\u{E71C}",
                CmdId::OpenHistory => "\u{E81C}",
                CmdId::ToggleMarks => "\u{E7C1}",
                CmdId::ToggleHidden => "\u{E7B3}",
                CmdId::ViewDetails => "\u{EA37}",
                CmdId::ViewColumns => "\u{E89A}",
                CmdId::ViewLargeIcons => "\u{E80A}",
                CmdId::ViewMediumIcons => "\u{E8A9}",
                CmdId::ViewExtraLargeIcons => "\u{E91B}",
                CmdId::ToggleDetailsPane => "\u{E90C}",
                CmdId::UnsplitDual => "\u{E8A1}",
                CmdId::OpenTerminal => "\u{E756}",
                CmdId::NewFolder => "\u{E8F4}",
            },
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PaletteEntry {
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) search_blob: String,
    pub(crate) shortcut: &'static str,
    pub(crate) kind: PaletteKind,
    pub(crate) base_score: i32,
}

fn norm(p: &Path) -> String {
    p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
}

fn display_path(p: &Path) -> String {
    if this_pc(p) {
        pc_label().to_string()
    } else if is_home(p) {
        home_label().to_string()
    } else if is_bin(p) {
        t!("Корзина", "Recycle Bin", ja: "ごみ箱", zh: "回收站", ko: "휴지통").to_string()
    } else {
        p.to_string_lossy().into_owned()
    }
}

/// Collects all Quick Jump candidates from live Explorer state (tabs, favorites, pins, subfolders, frequent folders, commands).
pub(crate) fn collect_all() -> Vec<PaletteEntry> {
    let mut out = Vec::with_capacity(96);
    let mut seen_dirs: HashSet<String> = HashSet::new();

    let (cur_dir, active_tab, tabs, subfolders) = ST.with(|c| {
        c.try_borrow().map_or_else(
            |_| (PathBuf::new(), 0usize, Vec::new(), Vec::new()),
            |st| {
                let tabs: Vec<(usize, PathBuf)> = st
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(i, t)| (i, t.dir.clone()))
                    .collect();
                let subs: Vec<PathBuf> = if !no_folder(&st.dir) && !ui::searching() {
                    let collect = |rows: &[Row]| -> Vec<PathBuf> {
                        rows.iter()
                            .filter(|r| !r.hdr && r.dir)
                            .take(40)
                            .map(|r| crate::exact::row_path(&st.dir, &r.name))
                            .collect()
                    };
                    filter::with_full_rows(&st.dir, collect).unwrap_or_else(|| collect(&st.rows))
                } else {
                    Vec::new()
                };
                (st.dir.clone(), st.active, tabs, subs)
            },
        )
    });

    // 1. Open tabs (other tabs first so jumping between tabs is instant)
    for (idx, tdir) in &tabs {
        if *idx == active_tab {
            continue;
        }
        let title = label(tdir);
        let sub = display_path(tdir);
        let blob = format!("{title} {sub} tab タブ {}", idx + 1).to_lowercase();
        out.push(PaletteEntry {
            title,
            subtitle: sub,
            search_blob: blob,
            shortcut: "",
            kind: PaletteKind::Tab(*idx),
            base_score: 520 - (*idx as i32).min(30),
        });
    }

    // 2. Favorites (colored folders)
    for (i, fdir) in labels::folders().into_iter().enumerate() {
        let key = norm(&fdir);
        if key.is_empty() || !seen_dirs.insert(key) {
            continue;
        }
        let color = labels::color(&fdir).unwrap_or(0xF6823B);
        let title = label(&fdir);
        let sub = display_path(&fdir);
        let blob = format!("{title} {sub} favorite お気に入り").to_lowercase();
        out.push(PaletteEntry {
            title,
            subtitle: sub,
            search_blob: blob,
            shortcut: "",
            kind: PaletteKind::Favorite(fdir, color),
            base_score: 480 - (i as i32).min(40),
        });
    }

    // 3. Quick access pins + built-in roots (Home, This PC, Recycle Bin)
    let known = pins::known_folders();
    for (i, pdir) in pins::load(&known).into_iter().enumerate() {
        let key = norm(&pdir);
        if key.is_empty() || !seen_dirs.insert(key) {
            continue;
        }
        let title = label(&pdir);
        let sub = display_path(&pdir);
        let blob = format!("{title} {sub} quick pin クイック").to_lowercase();
        out.push(PaletteEntry {
            title,
            subtitle: sub,
            search_blob: blob,
            shortcut: "",
            kind: PaletteKind::QuickAccess(pdir),
            base_score: 440 - (i as i32).min(40),
        });
    }
    for (p, title, aliases, bonus) in [
        (PathBuf::from(THIS_PC), pc_label().to_string(), "this pc computer コンピューター PC", 410),
        (PathBuf::from(HOME), home_label().to_string(), "home quick access ホーム", 405),
        (PathBuf::from(BIN), t!("Корзина", "Recycle Bin", ja: "ごみ箱", zh: "回收站", ko: "휴지통").to_string(), "recycle bin trash ごみ箱 ゴミ箱", 390),
    ] {
        let key = norm(&p);
        if seen_dirs.insert(key) {
            out.push(PaletteEntry {
                title: title.clone(),
                subtitle: title.clone(),
                search_blob: format!("{title} {aliases}").to_lowercase(),
                shortcut: "",
                kind: PaletteKind::QuickAccess(p),
                base_score: bonus,
            });
        }
    }

    // 4. Frequent folders (ranked by decayed visit frequency from folders.txt)
    for (i, (fdir, score)) in folders::frequent_folders(70).into_iter().enumerate() {
        let key = norm(&fdir);
        if key.is_empty() || key == norm(&cur_dir) || !seen_dirs.insert(key) {
            continue;
        }
        let title = label(&fdir);
        let sub = display_path(&fdir);
        let boost = (score.min(40.0) * 2.0) as i32;
        out.push(PaletteEntry {
            title: title.clone(),
            subtitle: sub.clone(),
            search_blob: format!("{title} {sub}").to_lowercase(),
            shortcut: "",
            kind: PaletteKind::Frequent(fdir),
            base_score: 360 + boost - (i as i32).min(60),
        });
    }

    // 5. Direct subfolders of the current folder (instant drill-down)
    for (i, sdir) in subfolders.into_iter().enumerate() {
        let key = norm(&sdir);
        if key.is_empty() || !seen_dirs.insert(key) {
            continue;
        }
        let title = label(&sdir);
        let sub = display_path(&sdir);
        out.push(PaletteEntry {
            title: title.clone(),
            subtitle: sub.clone(),
            search_blob: format!("{title} {sub}").to_lowercase(),
            shortcut: "",
            kind: PaletteKind::Subfolder(sdir),
            base_score: 310 - (i as i32).min(40),
        });
    }

    // 6. Quick commands (searchable directly or via `>` prefix)
    let cmds: &[(CmdId, &str, &str, &str, &str)] = &[
        (
            CmdId::ToggleFilterBar,
            t!("Переключить панель фильтра", "Toggle in-folder filter bar", ar: "تبديل شريط التصفية داخل المجلد", ja: "フォルダー内フィルター バーを切り替え", pt: "Alternar barra de filtro da pasta", zh: "切换文件夹筛选栏", cs: "Přepnout panel filtru složky", es: "Alternar barra de filtro de carpeta", de: "Ordner-Filterleiste umschalten", fr: "Basculer la barre de filtre", tr: "Klasör içi filtre çubuğunu aç/kapat", tw: "切換資料夾內篩選列", ko: "폴더 내 필터 표시줄 전환", uk: "Перемкнути панель фільтра", pl: "Przełącz pasek filtra w folderze"),
            "filter bar フィルター 絞り込み",
            "Ctrl+Shift+F",
            "",
        ),
        (
            CmdId::OpenHistory,
            t!("Открыть историю операций", "Open operation history timeline", ar: "فتح سجل العمليات", ja: "操作履歴タイムラインを開く", pt: "Abrir histórico de operações", zh: "打开操作历史时间线", cs: "Otevřít historii operací", es: "Abrir historial de operaciones", de: "Verlauf der Vorgänge öffnen", fr: "Ouvrir l’historique des opérations", tr: "İşlem geçmişini aç", tw: "開啟操作歷程時間軸", ko: "작업 기록 타임라인 열기", uk: "Відкрити історію операцій", pl: "Otwórz historię operacji"),
            "history timeline undo revert 履歴 タイムライン 元に戻す",
            "",
            "",
        ),
        (
            CmdId::ToggleMarks,
            t!("Переключить синие метки (◆)", "Toggle blue diamond markers (◆)", ar: "تبديل علامات المعين الأزرق (◆)", ja: "青色マーカー (◆) を切り替え", pt: "Alternar marcadores de losango azul (◆)", zh: "切换蓝色菱形标记 (◆)", cs: "Přepnout modré značky (◆)", es: "Alternar marcadores de rombo azul (◆)", de: "Blaue Rauten-Markierungen (◆) umschalten", fr: "Basculer les marqueurs bleus (◆)", tr: "Mavi elmas işaretlerini aç/kapat (◆)", tw: "切換藍色菱形標記 (◆)", ko: "파란색 마커 (◆) 전환", uk: "Перемкнути сині мітки (◆)", pl: "Przełącz niebieskie znaczniki (◆)"),
            "mark diamond blue マーカー 青 ひし形",
            "",
            "",
        ),
        (
            CmdId::ViewColumns,
            t!("Вид: Колонки", "View: Columns", ar: "عرض: أعمدة", ja: "表示: カラム表示", pt: "Exibir: Colunas", zh: "查看: 分栏视图", cs: "Zobrazení: Sloupce", es: "Vista: Columnas", de: "Ansicht: Spalten", fr: "Affichage : Colonnes", tr: "Görünüm: Sütunlar", tw: "檢視：欄檢視", ko: "보기: 열", uk: "Вигляд: Стовпці", pl: "Widok: Kolumny"),
            "columns miller finder カラム 表示",
            "Ctrl+Shift+7",
            "",
        ),
        (
            CmdId::ViewDetails,
            t!("Вид: Таблица", "View: Details", ar: "عرض: التفاصيل", ja: "表示: 詳細", pt: "Exibir: Detalhes", zh: "查看: 详细信息", cs: "Zobrazení: Podrobnosti", es: "Vista: Detalles", de: "Ansicht: Details", fr: "Affichage : Détails", tr: "Görünüm: Ayrıntılar", tw: "檢視：詳細資料", ko: "보기: 자세히", uk: "Вигляд: Таблиця", pl: "Widok: Szczegóły"),
            "details list table 詳細 表示",
            "Ctrl+Shift+6",
            "",
        ),
        (
            CmdId::ViewLargeIcons,
            t!("Вид: Крупные значки", "View: Large icons", ar: "عرض: رموز كبيرة", ja: "表示: 大きいアイコン", pt: "Exibir: Ícones grandes", zh: "查看: 大图标", cs: "Zobrazení: Velké ikony", es: "Vista: Iconos grandes", de: "Ansicht: Große Symbole", fr: "Affichage : Grandes icônes", tr: "Görünüm: Büyük simgeler", tw: "檢視：大圖示", ko: "보기: 큰 아이콘", uk: "Вигляд: Великі значки", pl: "Widok: Duże ikony"),
            "large icons thumbnails 大きいアイコン サムネイル 表示",
            "Ctrl+Shift+2",
            "",
        ),
        (
            CmdId::ViewMediumIcons,
            t!("Вид: Обычные значки", "View: Medium icons", ar: "عرض: رموز متوسطة", ja: "表示: 中アイコン", pt: "Exibir: Ícones médios", zh: "查看: 中等图标", cs: "Zobrazení: Střední ikony", es: "Vista: Iconos medianos", de: "Ansicht: Mittelgroße Symbole", fr: "Affichage : Icônes moyennes", tr: "Görünüm: Orta boy simgeler", tw: "檢視：中圖示", ko: "보기: 보통 아이콘", uk: "Вигляд: Звичайні значки", pl: "Widok: Średnie ikony"),
            "medium icons 中アイコン 表示",
            "Ctrl+Shift+3",
            "",
        ),
        (
            CmdId::ViewExtraLargeIcons,
            t!("Вид: Огромные значки", "View: Extra large icons", ar: "عرض: رموز كبيرة جدًا", ja: "表示: 特大アイコン", pt: "Exibir: Ícones extra grandes", zh: "查看: 超大图标", cs: "Zobrazení: Extra velké ikony", es: "Vista: Iconos muy grandes", de: "Ansicht: Sehr große Symbole", fr: "Affichage : Très grandes icônes", tr: "Görünüm: Çok büyük simgeler", tw: "檢視：超大圖示", ko: "보기: 아주 큰 아이콘", uk: "Вигляд: Величезні значки", pl: "Widok: Bardzo duże ikony"),
            "extra large icons 特大アイコン 表示",
            "Ctrl+Shift+1",
            "",
        ),
        (
            CmdId::NewTab,
            t!("Новая вкладка", "New tab", ar: "علامة تبويب جديدة", ja: "新しいタブを開く", pt: "Nova aba", zh: "新建标签页", cs: "Nová karta", es: "Nueva pestaña", de: "Neuer Tab", fr: "Nouvel onglet", tr: "Yeni sekme", tw: "新增分頁", ko: "새 탭", uk: "Нова вкладка", pl: "Nowa karta"),
            "new tab タブ 新規",
            "Ctrl+T",
            "",
        ),
        (
            CmdId::ToggleHidden,
            t!("Показать / скрыть скрытые файлы", "Toggle hidden items", ar: "إظهار/إخفاء العناصر المخفية", ja: "隠しファイルの表示を切り替え", pt: "Alternar itens ocultos", zh: "切换隐藏文件", cs: "Přepnout skryté položky", es: "Alternar elementos ocultos", de: "Ausgeblendete Elemente umschalten", fr: "Afficher/masquer les éléments masqués", tr: "Gizli öğeleri aç/kapat", tw: "切換隱藏項目", ko: "숨긴 항목 전환", uk: "Показати/приховати приховані елементи", pl: "Przełącz ukryte elementy"),
            "hidden dotfiles 隠しファイル 隠し",
            "Ctrl+H",
            "",
        ),
        (
            CmdId::ToggleDetailsPane,
            t!("Панель сведений", "Toggle details pane", ar: "تبديل جزء التفاصيل", ja: "詳細ペインを切り替え", pt: "Alternar painel de detalhes", zh: "切换详细信息窗格", cs: "Přepnout podokno podrobností", es: "Alternar panel de detalles", de: "Detailbereich umschalten", fr: "Basculer le volet des détails", tr: "Ayrıntılar bölmesini aç/kapat", tw: "切換詳細資料窗格", ko: "세부 정보 창 전환", uk: "Перемкнути панель відомостей", pl: "Przełącz okienko szczegółów"),
            "details preview pane 詳細ペイン プレビュー",
            "Alt+P",
            "",
        ),
        (
            CmdId::OpenTerminal,
            t!("Открыть терминал здесь", "Open terminal here", ar: "فتح الوحدة الطرفية هنا", ja: "ここでターミナルを開く", pt: "Abrir terminal aqui", zh: "在此处打开终端", cs: "Otevřít terminál zde", es: "Abrir terminal aquí", de: "Terminal hier öffnen", fr: "Ouvrir le terminal ici", tr: "Terminali burada aç", tw: "在此處開啟終端機", ko: "여기서 터미널 열기", uk: "Відкрити термінал тут", pl: "Otwórz terminal tutaj"),
            "terminal powershell cmd wt ターミナル コマンドプロンプト",
            "`",
            "",
        ),
        (
            CmdId::NewFolder,
            t!("Создать новую папку", "Create new folder", ar: "إنشاء مجلد جديد", ja: "新しいフォルダーを作成", pt: "Criar nova pasta", zh: "新建文件夹", cs: "Vytvořit novou složku", es: "Crear nueva carpeta", de: "Neuen Ordner erstellen", fr: "Créer un nouveau dossier", tr: "Yeni klasör oluştur", tw: "建立新資料夾", ko: "새 폴더 만들기", uk: "Створити нову теку", pl: "Utwórz nowy folder"),
            "new folder mkdir 新規フォルダー 新しいフォルダー",
            "Ctrl+Shift+N",
            "",
        ),
    ];

    let run_sub = t!("Выполнить действие", "Run action", ar: "تنفيذ الإجراء", ja: "アクションを実行", pt: "Executar ação", zh: "执行操作", cs: "Spustit akci", es: "Ejecutar acción", de: "Aktion ausführen", fr: "Exécuter l’action", tr: "Eylemi çalıştır", tw: "執行動作", ko: "작업 실행", uk: "Виконати дію", pl: "Wykonaj akcję");
    for (i, &(id, title, aliases, shortcut, _)) in cmds.iter().enumerate() {
        out.push(PaletteEntry {
            title: title.to_string(),
            subtitle: run_sub.to_string(),
            search_blob: format!("{title} {aliases} command コマンド").to_lowercase(),
            shortcut,
            kind: PaletteKind::Command(id),
            base_score: 240 - i as i32,
        });
    }
    if dual::is_visible() {
        let title = t!("Разделить двойную панель", "Unsplit dual pane", ar: "إلغاء تقسيم اللوحة المزدوجة", ja: "デュアルペインを解除", pt: "Desfazer painel duplo", zh: "取消双窗格", cs: "Zrušit rozdělené podokno", es: "Desactivar panel doble", de: "Geteilte Ansicht aufheben", fr: "Dissocier le double volet", tr: "Çift bölmeyi ayır", tw: "取消雙窗格", ko: "이중 창 해제", uk: "Роз'єднати подвійну панель", pl: "Rozdziel podwójny panel");
        out.push(PaletteEntry {
            title: title.to_string(),
            subtitle: run_sub.to_string(),
            search_blob: format!("{title} dual split unsplit デュアルペイン 解除 command コマンド").to_lowercase(),
            shortcut: "",
            kind: PaletteKind::Command(CmdId::UnsplitDual),
            base_score: 260,
        });
    }

    out
}

/// Checks if `needle` is an ordered fuzzy subsequence of `haystack` (both already lowercase).
fn is_subsequence(haystack: &str, needle: &str) -> bool {
    let mut hi = haystack.chars();
    for nc in needle.chars() {
        if !hi.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

/// Scores a single lowercase `token` against a lowercase `target`. Returns `None` if no match.
fn score_token(target: &str, token: &str) -> Option<i32> {
    if token.is_empty() {
        return Some(0);
    }
    if target == token {
        return Some(160);
    }
    if target.starts_with(token) {
        return Some(125);
    }
    if let Some(pos) = target.find(token) {
        let boundary = pos == 0
            || target[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| matches!(c, ' ' | '\\' | '/' | '_' | '-' | '.' | ':' | '('));
        return Some(if boundary { 92 } else { 62 } - (pos as i32).min(30));
    }
    if token.chars().count() >= 2 && is_subsequence(target, token) {
        return Some(28);
    }
    None
}

/// Filters and ranks `all` against `raw_query`. Prefix `>` narrows exclusively to commands.
pub(crate) fn filter_entries(all: &[PaletteEntry], raw_query: &str) -> Vec<PaletteEntry> {
    let trimmed = raw_query.trim();
    let (cmd_only, q) = match trimmed.strip_prefix('>') {
        Some(rest) => (true, rest.trim()),
        None => (false, trimmed),
    };

    let tokens: Vec<String> = q.split_whitespace().map(str::to_lowercase).collect();
    let mut scored: Vec<(i32, usize)> = Vec::with_capacity(all.len());

    for (idx, e) in all.iter().enumerate() {
        if cmd_only && !e.kind.is_command() {
            continue;
        }
        if tokens.is_empty() {
            scored.push((e.base_score, idx));
            continue;
        }
        let title_low = e.title.to_lowercase();
        let mut total = 0i32;
        let mut ok = true;
        for tok in &tokens {
            let best_tok = score_token(&title_low, tok)
                .map(|s| s + 50)
                .or_else(|| score_token(&e.search_blob, tok));
            match best_tok {
                Some(s) => total += s,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            scored.push((total * 4 + e.base_score, idx));
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(60);
    scored.into_iter().map(|(_, idx)| all[idx].clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_folder(title: &str, path: &str, kind: PaletteKind, base_score: i32) -> PaletteEntry {
        PaletteEntry {
            title: title.into(),
            subtitle: path.into(),
            search_blob: format!("{title} {path}").to_lowercase(),
            shortcut: "",
            kind,
            base_score,
        }
    }

    #[test]
    fn ranking_prefers_title_prefix_and_supports_fuzzy_and_command_prefix() {
        let entries = vec![
            mk_folder("Downloads", r"C:\Users\demo\Downloads", PaletteKind::QuickAccess(r"C:\Users\demo\Downloads".into()), 440),
            mk_folder("Project_2026", r"F:\Work\Project_2026", PaletteKind::Frequent(r"F:\Work\Project_2026".into()), 390),
            mk_folder("作曲", r"G:\マイドライブ\作曲", PaletteKind::Favorite(r"G:\マイドライブ\作曲".into(), 0x6CA430), 480),
            PaletteEntry {
                title: "表示: カラム表示".into(),
                subtitle: "アクションを実行".into(),
                search_blob: "表示: カラム表示 columns miller カラム".into(),
                shortcut: "Ctrl+Shift+7",
                kind: PaletteKind::Command(CmdId::ViewColumns),
                base_score: 230,
            },
        ];

        // Empty query orders by base_score (Favorite > QuickAccess > Frequent > Command)
        let empty = filter_entries(&entries, "");
        assert_eq!(empty.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(), ["作曲", "Downloads", "Project_2026", "表示: カラム表示"]);

        // Prefix match on English title
        let dl = filter_entries(&entries, "down");
        assert_eq!(dl.len(), 1);
        assert_eq!(dl[0].title, "Downloads");

        // Multi-token path + name match
        let proj = filter_entries(&entries, "work 2026");
        assert_eq!(proj.len(), 1);
        assert_eq!(proj[0].title, "Project_2026");

        // Fuzzy subsequence match ("p26" -> "Project_2026")
        let fuzzy = filter_entries(&entries, "p26");
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].title, "Project_2026");

        // `>` restricts strictly to commands
        let cmd = filter_entries(&entries, ">カラム");
        assert_eq!(cmd.len(), 1);
        assert_eq!(cmd[0].kind, PaletteKind::Command(CmdId::ViewColumns));
        assert!(filter_entries(&entries, ">Downloads").is_empty());
    }
}
