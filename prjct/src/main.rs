//! Мини-проводник на Rust (egui/eframe), компилируемый в WASM.
//!
//! Архитектура: UI целиком на Rust (egui рисует в <canvas>), все обращения
//! к браузерным API собраны в одном inline-JS модуле — File System Access API
//! («Выбрать папку») и OPFS («OPFS-демо»). Асинхронные результаты приходят
//! в цикл egui через канал mpsc.

#[cfg(target_arch = "wasm32")]
mod app {
    use eframe::egui;
    use js_sys::Array;
    use std::sync::mpsc::{channel, Receiver, Sender};
    use wasm_bindgen::prelude::*;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::{spawn_local, JsFuture};

    const PREVIEW_LIMIT: usize = 200_000; // лимит текстового предпросмотра, байт

    // ------------------------------------------------------------------
    // Единственное место, где Rust встречается с браузером: маленький
    // JS-модуль. Каждая функция возвращает null при ошибке или отмене —
    // на стороне Rust это проверяется как Option.
    // ------------------------------------------------------------------
    #[wasm_bindgen(inline_js = r##"
    export async function pickDir() {
      if (!window.showDirectoryPicker) return null;
      try { return await window.showDirectoryPicker({ mode: 'read' }); }
      catch (e) { return null; }
    }
    export async function opfsRoot() {
      try { return await navigator.storage.getDirectory(); }
      catch (e) { return null; }
    }
    export async function listDir(dir) {
      try {
        const out = [];
        for await (const e of dir.values()) out.push([e.name, e.kind]);
        return out;
      } catch (e) { return null; }
    }
    export async function getSubDir(dir, name) {
      try { return await dir.getDirectoryHandle(name); }
      catch (e) { return null; }
    }
    export async function readFile(dir, name, limit) {
      try {
        const fh = await dir.getFileHandle(name);
        const f = await fh.getFile();
        if (f.size > limit) return null;
        return [f.size, f.type || 'unknown', await f.text()];
      } catch (e) { return null; }
    }
    export async function writeDemo(dir) {
      try {
        const files = {
          'readme.txt': 'Это OPFS — виртуальная файловая система, которую браузер выдает странице.\n\nНастоящие папки открываются кнопкой «Выбрать папку»\n(File System Access API — Chrome/Edge).\n\nНи один файл не покидает песочницу браузера.',
          'заметки.md': '# План\n- написать проводник на Rust\n- скомпилировать его в WASM\n- показать керфусу\n',
          'data/table.csv': 'id,name,kind\n1,kerfur,robot\n2,roomba,robot\n',
          'src/main.rs': 'fn main() {\n    println!("Привет из OPFS!");\n}\n',
          'src/lib.rs': 'pub fn hello() -> &\'static str {\n    "hello"\n}\n',
        };
        let n = 0;
        for (const [path, text] of Object.entries(files)) {
          const parts = path.split('/');
          const name = parts.pop();
          let d = dir;
          for (const p of parts) d = await d.getDirectoryHandle(p, { create: true });
          const fh = await d.getFileHandle(name, { create: true });
          const w = await fh.createWritable();
          await w.write(text);
          await w.close();
          n += 1;
        }
        return n;
      } catch (e) { return -1; }
    }
    "##)]
    extern "C" {
        #[wasm_bindgen(js_name = pickDir)]
        fn js_pick_dir() -> js_sys::Promise;
        #[wasm_bindgen(js_name = opfsRoot)]
        fn js_opfs_root() -> js_sys::Promise;
        #[wasm_bindgen(js_name = listDir)]
        fn js_list_dir(dir: JsValue) -> js_sys::Promise;
        #[wasm_bindgen(js_name = getSubDir)]
        fn js_get_sub_dir(dir: JsValue, name: String) -> js_sys::Promise;
        #[wasm_bindgen(js_name = readFile)]
        fn js_read_file(dir: JsValue, name: String, limit: usize) -> js_sys::Promise;
        #[wasm_bindgen(js_name = writeDemo)]
        fn js_write_demo(dir: JsValue) -> js_sys::Promise;
    }

    // Обёртки: Promise -> Future -> Option (null => None)
    fn js_ok(r: Result<JsValue, JsValue>) -> Option<JsValue> {
        r.ok().filter(|v| !v.is_null() && !v.is_undefined())
    }

    async fn pick_dir() -> Option<JsValue> {
        js_ok(JsFuture::from(js_pick_dir()).await)
    }

    async fn opfs_root() -> Option<JsValue> {
        js_ok(JsFuture::from(js_opfs_root()).await)
    }

    async fn get_sub_dir(dir: &JsValue, name: &str) -> Option<JsValue> {
        js_ok(JsFuture::from(js_get_sub_dir(dir.clone(), name.to_string())).await)
    }

    async fn list_all(dir: &JsValue) -> Option<Vec<Entry>> {
        let v = js_ok(JsFuture::from(js_list_dir(dir.clone())).await)?;
        let arr = Array::from(&v);
        let mut out = Vec::with_capacity(arr.length() as usize);
        for i in 0..arr.length() {
            let pair = Array::from(&arr.get(i));
            let name = pair.get(0).as_string()?;
            let kind = pair.get(1).as_string().unwrap_or_else(|| "file".into());
            out.push(Entry { name, kind });
        }
        // сначала папки, внутри — по алфавиту
        out.sort_by(|a, b| {
            a.kind.cmp(&b.kind).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Some(out)
    }

    async fn read_file(dir: &JsValue, name: &str) -> Option<(u64, String, String)> {
        let v = js_ok(JsFuture::from(js_read_file(dir.clone(), name.to_string(), PREVIEW_LIMIT)).await)?;
        let a = Array::from(&v);
        let size = a.get(0).dyn_ref::<js_sys::Number>()?.value_of() as u64;
        let mime = a.get(1).as_string().unwrap_or_else(|| "unknown".into());
        let text = a.get(2).as_string()?;
        Some((size, mime, text))
    }

    async fn write_demo(dir: &JsValue) -> f64 {
        js_ok(JsFuture::from(js_write_demo(dir.clone())).await)
            .and_then(|v| v.dyn_ref::<js_sys::Number>().map(|n| n.value_of()))
            .unwrap_or(-1.0)
    }

    // ------------------------------------------------------------------
    // Модель приложения
    // ------------------------------------------------------------------
    #[derive(Clone)]
    struct Entry {
        name: String,
        kind: String, // "directory" | "file"
    }

    struct Preview {
        name: String,
        size: u64,
        mime: String,
        text: String,
    }

    /// egui перерисовывается по кадрам, поэтому асинхронные операции
    /// (spawn_local) отправляют результат в канал, а update() забирает
    /// его через try_recv в начале кадра.
    enum Job {
        RootSet(JsValue, String), // установить корень
        Push(JsValue, String),    // войти в подпапку
        Entries(Vec<Entry>),
        File(Option<Preview>),
        Status(String),
    }

    fn fmt_size(size: u64) -> String {
        if size < 1024 {
            format!("{size} Б")
        } else {
            format!("{:.1} КБ", size as f64 / 1024.0)
        }
    }

    pub struct ExplorerApp {
        tx: Sender<Job>,
        rx: Receiver<Job>,
        stack: Vec<JsValue>, // стек дескрипторов папок; stack[0] — корень
        path: Vec<String>,   // хлебные крошки, 1:1 к stack
        entries: Vec<Entry>,
        loading: bool,
        status: String,
        preview: Option<Preview>,
    }

    impl ExplorerApp {
        pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
            let (tx, rx) = channel();
            Self {
                tx,
                rx,
                stack: vec![],
                path: vec![],
                entries: vec![],
                loading: false,
                status: "Выберите настоящую папку (Chrome/Edge) или создайте OPFS-демо — работает во всех браузерах.".into(),
                preview: None,
            }
        }

        fn current(&self) -> Option<&JsValue> {
            self.stack.last()
        }

        fn list_dir(&mut self, dir: JsValue, ctx: &egui::Context) {
            self.loading = true;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            spawn_local(async move {
                let job = match list_all(&dir).await {
                    Some(list) => Job::Entries(list),
                    None => Job::Status("Не удалось прочитать папку".into()),
                };
                let _ = tx.send(job);
                ctx.request_repaint();
            });
        }

        fn pick_root(&mut self, ctx: &egui::Context) {
            self.loading = true;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            spawn_local(async move {
                match pick_dir().await {
                    None => {
                        let _ = tx.send(Job::Status(
                            "Пикер отменён или не поддерживается этим браузером".into(),
                        ));
                    }
                    Some(dir) => {
                        let _ = tx.send(Job::RootSet(dir.clone(), "Папка".into()));
                        let job = match list_all(&dir).await {
                            Some(list) => Job::Entries(list),
                            None => Job::Status("Не удалось прочитать папку".into()),
                        };
                        let _ = tx.send(job);
                    }
                }
                ctx.request_repaint();
            });
        }

        fn opfs_demo(&mut self, ctx: &egui::Context) {
            self.loading = true;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            spawn_local(async move {
                match opfs_root().await {
                    None => {
                        let _ = tx.send(Job::Status("OPFS недоступен в этом браузере".into()));
                    }
                    Some(root) => {
                        let n = write_demo(&root).await;
                        let msg = if n >= 0.0 {
                            format!("Записано демо-файлов: {}", n as i32)
                        } else {
                            "Ошибка записи в OPFS".into()
                        };
                        let _ = tx.send(Job::Status(msg));
                        let _ = tx.send(Job::RootSet(root.clone(), "OPFS".into()));
                        let job = match list_all(&root).await {
                            Some(list) => Job::Entries(list),
                            None => Job::Status("Не удалось прочитать OPFS".into()),
                        };
                        let _ = tx.send(job);
                    }
                }
                ctx.request_repaint();
            });
        }

        fn enter_dir(&mut self, name: &str, ctx: &egui::Context) {
            let dir = match self.current() {
                Some(d) => d.clone(),
                None => return,
            };
            self.loading = true;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            let name = name.to_string();
            spawn_local(async move {
                match get_sub_dir(&dir, &name).await {
                    None => {
                        let _ = tx.send(Job::Status(format!("Не удалось открыть «{name}»")));
                    }
                    Some(sub) => {
                        let _ = tx.send(Job::Push(sub.clone(), name));
                        let job = match list_all(&sub).await {
                            Some(list) => Job::Entries(list),
                            None => Job::Status("Не удалось прочитать папку".into()),
                        };
                        let _ = tx.send(job);
                    }
                }
                ctx.request_repaint();
            });
        }

        fn open_file(&mut self, name: &str, ctx: &egui::Context) {
            let dir = match self.current() {
                Some(d) => d.clone(),
                None => return,
            };
            self.loading = true;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            let name = name.to_string();
            spawn_local(async move {
                let job = match read_file(&dir, &name).await {
                    Some((size, mime, text)) => {
                        Job::File(Some(Preview { name, size, mime, text }))
                    }
                    None => Job::Status(
                        "Не удалось прочитать файл — возможно, он больше лимита предпросмотра"
                            .into(),
                    ),
                };
                let _ = tx.send(job);
                ctx.request_repaint();
            });
        }

        fn jump(&mut self, level: usize, ctx: &egui::Context) {
            if level >= self.stack.len() {
                return;
            }
            self.stack.truncate(level + 1);
            self.path.truncate(level + 1);
            self.preview = None;
            let dir = self.stack[level].clone();
            self.list_dir(dir, ctx);
        }

        fn drain_jobs(&mut self) {
            while let Ok(job) = self.rx.try_recv() {
                match job {
                    Job::RootSet(h, label) => {
                        self.stack = vec![h];
                        self.path = vec![label];
                        self.preview = None;
                        self.entries.clear();
                    }
                    Job::Push(h, name) => {
                        self.stack.push(h);
                        self.path.push(name);
                        self.preview = None;
                        self.entries.clear();
                    }
                    Job::Entries(list) => {
                        self.entries = list;
                        self.loading = false;
                    }
                    Job::File(p) => {
                        self.preview = p;
                        self.loading = false;
                    }
                    Job::Status(s) => {
                        self.status = s;
                        self.loading = false;
                    }
                }
            }
        }
    }

    impl eframe::App for ExplorerApp {
        fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            self.drain_jobs();

            // -------- верхняя панель: действия + хлебные крошки --------
            egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!self.loading, egui::Button::new("Выбрать папку"))
                        .clicked()
                    {
                        self.pick_root(ctx);
                    }
                    if ui
                        .add_enabled(!self.loading, egui::Button::new("OPFS-демо"))
                        .clicked()
                    {
                        self.opfs_demo(ctx);
                    }
                    if ui
                        .add_enabled(!self.loading && self.stack.len() > 1, egui::Button::new("⬆ Вверх"))
                        .clicked()
                    {
                        self.jump(self.stack.len() - 2, ctx);
                    }
                    ui.separator();
                    for i in 0..self.path.len() {
                        if i > 0 {
                            ui.label("/");
                        }
                        let label = self.path[i].clone();
                        if ui
                            .add(egui::Button::new(egui::RichText::new(label).weak()))
                            .clicked()
                        {
                            self.jump(i, ctx);
                        }
                    }
                    if self.loading {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add(egui::Spinner::new());
                        });
                    }
                });
                ui.add_space(4.0);
            });

            // -------- левая панель: справка и статистика --------
            egui::SidePanel::left("info").show(ctx, |ui| {
                ui.add_space(4.0);
                ui.heading("Как это работает");
                ui.separator();
                ui.small("WASM в браузере не видит вашу файловую систему. Проводник получает только то, что вы ему отдали:");
                ui.label("• «Выбрать папку» — File System Access API: настоящие папки, только чтение (Chrome/Edge);");
                ui.label("• «OPFS-демо» — виртуальная ФС браузера: работает везде, файлы не покидают песочницу.");
                ui.separator();
                ui.monospace(format!("Путь: /{}", self.path.join("/")));
                ui.monospace(format!("Объектов: {}", self.entries.len()));
            });

            // -------- предпросмотр файла (опционально) --------
            if self.preview.is_some() {
                egui::TopBottomPanel::bottom("preview").show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(p) = self.preview.as_ref() {
                            ui.strong(p.name.clone());
                            ui.weak(format!("{} · {}", fmt_size(p.size), p.mime));
                        }
                        if ui.small_button("× закрыть").clicked() {
                            self.preview = None;
                        }
                    });
                    if let Some(p) = self.preview.as_mut() {
                        egui::ScrollArea::vertical().max_height(230.0).show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut p.text)
                                    .desired_rows(8)
                                    .desired_width(f32::INFINITY)
                                    .font(egui::TextStyle::Monospace),
                            );
                        });
                    }
                });
            }

            // -------- строка статуса --------
            egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.small(self.status.clone());
                });
            });

            // -------- центральная область: список --------
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.heading("Файлы и папки");
                ui.separator();
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    if self.entries.is_empty() && !self.loading {
                        ui.weak("Пусто. Выберите папку или создайте OPFS-демо кнопками сверху.");
                    }
                    let entries = self.entries.clone();
                    for e in &entries {
                        ui.horizontal(|ui| {
                            let name = e.name.clone();
                            if e.kind == "directory" {
                                ui.label(egui::RichText::new("▸").strong());
                                if ui
                                    .add(egui::Button::new(
                                        egui::RichText::new(format!("{name}/")).strong(),
                                    ))
                                    .clicked()
                                {
                                    self.enter_dir(&name, ctx);
                                }
                            } else {
                                ui.label(" ");
                                if ui.add(egui::Button::new(name.clone())).clicked() {
                                    self.open_file(&name, ctx);
                                }
                            }
                        });
                    }
                });
            });
        }
    }

    pub fn run() {
        let web_options = eframe::WebOptions::default();
        spawn_local(async move {
            eframe::WebRunner::new()
                .start(
                    "the_canvas_id",
                    web_options,
                    Box::new(|cc| Ok(Box::new(ExplorerApp::new(cc)))),
                )
                .await
                .expect("не удалось запустить eframe");
        });
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {
    app::run();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("Это WASM-приложение: соберите его через trunk (см. README.md).");
    eprintln!("  rustup target add wasm32-unknown-unknown");
    eprintln!("  cargo install trunk --locked");
    eprintln!("  trunk serve");
}
