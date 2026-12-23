pub mod argumentos;
mod commands;
mod instancia_unica;
mod structs;

use crate::argumentos::Invocacion;
use crate::commands::{
    async_close_shell, async_confirm_startup_command_delivered, async_create_shell,
    async_get_shell_status, async_resize_pty, async_take_startup_command, async_write_to_pty,
    clipboard_read_text, clipboard_write_text, hide_overlay, is_overlay_mode, show_overlay,
};
use crate::structs::{AppState, LaunchIntent};
use shell_words::split as split_shell_words;
use std::{
    collections::HashMap,
    env,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    sync::Arc,
};
use tauri::{async_runtime::Mutex as AsyncMutex, Manager};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Where the translations are. The plugin only probes paths relative to the
/// binary and to the working directory, and none of those exist for a binary in
/// /usr/bin, so the installed location has to be named explicitly or the tab bar
/// shows translation keys.
fn locales_dir() -> Option<String> {
    let candidates = [
        PathBuf::from("locales"),
        PathBuf::from("src-tauri/locales"),
        PathBuf::from("/usr/share/vasak-terminal/locales"),
    ];

    candidates
        .into_iter()
        .find(|path| path.is_dir())
        .map(|path| path.to_string_lossy().into_owned())
}

/// Picks the startup language from the session locale, falling back to Spanish,
/// which is what the UI shipped with before it was translatable.
fn default_locale() -> String {
    let raw = env::var("LC_ALL")
        .or_else(|_| env::var("LC_MESSAGES"))
        .or_else(|_| env::var("LANG"))
        .unwrap_or_default();

    match raw.split(['_', '.', '@']).next().unwrap_or("") {
        "en" => "en".to_string(),
        _ => "es".to_string(),
    }
}

fn shell_escape_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn is_probable_script(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|v| v.to_str()) {
        let ext = ext.to_ascii_lowercase();
        if matches!(
            ext.as_str(),
            "sh" | "bash" | "zsh" | "ksh" | "fish" | "command"
        ) {
            return true;
        }
    }

    if let Ok(mut file) = File::open(path) {
        let mut first_two_bytes = [0_u8; 2];
        if file.read_exact(&mut first_two_bytes).is_ok() {
            return first_two_bytes == *b"#!";
        }
    }

    false
}

fn read_shebang_tokens(path: &Path) -> Option<Vec<String>> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut first_line = String::new();
    let bytes_read = reader.read_line(&mut first_line).ok()?;

    if bytes_read == 0 || !first_line.starts_with("#!") {
        return None;
    }

    let shebang = first_line
        .trim_end_matches(['\n', '\r'])
        .trim_start_matches("#!")
        .trim();

    if shebang.is_empty() {
        None
    } else {
        split_shell_words(shebang)
            .ok()
            .filter(|tokens| !tokens.is_empty())
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    false
}

fn fallback_interpreter_from_extension(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "sh" | "command" => Some("sh"),
        "bash" => Some("bash"),
        "zsh" => Some("zsh"),
        "ksh" => Some("ksh"),
        "fish" => Some("fish"),
        "py" => Some("python3"),
        "rb" => Some("ruby"),
        "pl" => Some("perl"),
        _ => None,
    }
}

fn build_script_command(path: &Path) -> Option<String> {
    let escaped_file = shell_escape_single_quoted(&path.to_string_lossy());

    if let Some(shebang_tokens) = read_shebang_tokens(path) {
        let escaped_tokens = shebang_tokens
            .iter()
            .map(|token| shell_escape_single_quoted(token))
            .collect::<Vec<_>>()
            .join(" ");
        return Some(format!("{escaped_tokens} {escaped_file}\n"));
    }

    if is_executable(path) {
        return Some(format!("{escaped_file}\n"));
    }

    if let Some(interpreter) = fallback_interpreter_from_extension(path) {
        return Some(format!("{interpreter} {escaped_file}\n"));
    }

    None
}

/// El comando de arranque a partir de argumentos sueltos, resueltos contra un
/// directorio base —el `cwd` de quien invocó—. El primer argumento que exista
/// como ruta decide: un directorio hace un `cd`, un guion se corre. Resolver
/// contra la base importa para las ventanas nuevas: una segunda invocación trae
/// su propio `cwd`, y un argumento relativo es relativo a ése, no al del proceso
/// que ya estaba corriendo.
fn startup_command_de(args: &[String], base: &Path) -> Option<String> {
    let launch_target = args
        .iter()
        .map(|arg| {
            let ruta = PathBuf::from(arg);
            if ruta.is_absolute() {
                ruta
            } else {
                base.join(ruta)
            }
        })
        .find(|arg| arg.exists())?;

    if launch_target.is_dir() {
        let escaped_dir = shell_escape_single_quoted(&launch_target.to_string_lossy());
        return Some(format!("cd {escaped_dir}\n"));
    }

    if !launch_target.is_file() || !is_probable_script(&launch_target) {
        return None;
    }

    build_script_command(&launch_target)
}

fn resolve_startup_command_from_args() -> Option<String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let base = env::current_dir().unwrap_or_default();
    startup_command_de(&args, &base)
}

/// Abre una ventana nueva sobre este mismo backend para una segunda invocación,
/// en lugar de levantar otro proceso. Siembra la intención de lanzamiento de la
/// ventana —su programa `-e` y su comando de arranque— keyada por el label antes
/// de construirla, así la primera pestaña recibe lo suyo y no lo de otra ventana.
/// Calcula la intención de lanzamiento de una ventana —qué PATH mirar, el programa
/// `-e` y el comando de arranque— a partir de su `argv`, su `cwd` y el entorno
/// forwardeado. Separada de `abrir_ventana` para poder probar la lógica sin
/// construir una ventana de Tauri.
fn intent_de_invocacion(
    argv: &[String],
    cwd: PathBuf,
    entorno: Option<Vec<(String, String)>>,
) -> LaunchIntent {
    // `argv` llega con el nombre del programa de primero, igual que en `main`.
    let args = argv.get(1..).unwrap_or(&[]);
    // El PATH de quien invocó, forwardeado: desambiguar un `-e "x y"` y resolver
    // un nombre pelado tienen que mirar el mismo PATH con el que después se
    // spawnea, no el del backend residente. Sin entorno forwardeado, el del
    // proceso.
    let rutas = match &entorno {
        Some(env) => crate::argumentos::rutas_de_entorno(env),
        None => crate::argumentos::rutas_del_entorno(),
    };
    // Con el `cwd` de quien invocó: un `-e ./guion` suyo es relativo a ése, no al
    // del backend que ya estaba corriendo.
    let inv = crate::argumentos::leer_en_con_rutas(args, &cwd, &rutas);

    // El comando de arranque sólo cuando no hay `-e`, igual que en la ventana
    // inicial: con `-e` el programa pedido es el único candidato.
    let startup_command = if inv.comando.is_none() {
        startup_command_de(args, &cwd)
    } else {
        None
    };

    LaunchIntent {
        program: inv.comando,
        startup_command,
        startup_claim: None,
        cwd: Some(cwd),
        env: entorno,
    }
}

pub fn abrir_ventana(
    app: &tauri::AppHandle,
    argv: &[String],
    cwd: PathBuf,
    entorno: Option<Vec<(String, String)>>,
) -> Result<(), String> {
    let intent = intent_de_invocacion(argv, cwd, entorno);

    let state = app.state::<AppState>();
    let n = state
        .next_window
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let label = format!("term-{n}");

    {
        let mut mapa = state.launch.lock().unwrap_or_else(|e| e.into_inner());
        mapa.insert(label.clone(), intent);
    }

    let construccion =
        tauri::WebviewWindowBuilder::new(app, &label, tauri::WebviewUrl::App("index.html".into()))
            .title("Vasak Terminal")
            .inner_size(800.0, 600.0)
            .decorations(false)
            .transparent(true)
            .build();

    if let Err(error) = construccion {
        // Sin ventana no hay quién reclame la intención: no dejarla colgada en el
        // mapa ocupando el label.
        {
            let mut mapa = state.launch.lock().unwrap_or_else(|e| e.into_inner());
            mapa.remove(&label);
        }
        let mensaje = format!("no se pudo abrir la ventana nueva: {error}");
        eprintln!("[vasak-terminal] {mensaje}");
        return Err(mensaje);
    }

    Ok(())
}

pub fn run(invocacion: Invocacion) {
    let Invocacion {
        overlay: is_overlay,
        comando,
    } = invocacion;

    // El comando de arranque y el `-e` son dos caminos para lo mismo y no se
    // mezclan: `-e` nombra el programa, y esto otro mira si un argumento suelto
    // es un directorio al que entrar o un guion que correr —lo que llega por el
    // `%f` del .desktop—. Con un `-e` dado, ese rastreo sobra: sus argumentos
    // son del programa, y alguno bien puede ser un archivo que existe.
    // Que el programa exista, antes de abrir nada.
    //
    // Sin esto la ventana se abre igual y se queda vacía: el error sale por la
    // consola del webview y quien la lanzó no se entera nunca. Con esto no hay
    // ventana, hay un mensaje, y el código de salida es el 127 con el que una
    // shell contesta «no encontré ese programa», así que un llamador puede
    // probar con otra terminal.
    if let Some(argv) = comando.as_ref() {
        if !argumentos::esta_disponible(&argv[0], &argumentos::rutas_del_entorno()) {
            eprintln!("vasak-terminal: {}: no se encontró el programa", argv[0]);
            std::process::exit(127);
        }
    }

    let startup_command = if !is_overlay && comando.is_none() {
        resolve_startup_command_from_args()
    } else {
        None
    };

    // La ventana inicial es `main`; su intención de lanzamiento sale de esta
    // primera invocación. Las ventanas que abra una segunda invocación se siembran
    // en el callback de instancia única, cada una keyada por su propio label.
    let mut launch = HashMap::new();
    launch.insert(
        "main".to_string(),
        LaunchIntent {
            program: comando,
            startup_command,
            startup_claim: None,
            cwd: env::current_dir().ok(),
            // La ventana inicial ya corre en el entorno de su propio lanzador: no
            // hay nada que forwardear.
            env: None,
        },
    );

    let mut builder = tauri::Builder::default()
        .manage(AppState {
            sessions: Arc::new(AsyncMutex::new(HashMap::new())),
            launch: std::sync::Mutex::new(launch),
            is_overlay,
            next_window: std::sync::atomic::AtomicU32::new(1),
        })
        .invoke_handler(tauri::generate_handler![
            async_write_to_pty,
            async_resize_pty,
            async_create_shell,
            async_close_shell,
            async_get_shell_status,
            async_take_startup_command,
            async_confirm_startup_command_delivered,
            clipboard_read_text,
            clipboard_write_text,
            is_overlay_mode,
            show_overlay,
            hide_overlay,
            commands::webkit::tune_webview
        ])
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_config_manager::init())
        .plugin(tauri_plugin_vicons::init())
        // El diario del sistema, con el nombre de esta aplicación. Va **primero**
        // de todos los plugins: instala el gancho de pánico, y un pánico mientras
        // arranca otro plugin es de los más probables y de los que menos rastro
        // dejan — sin esto sólo queda un volcado de núcleo sin símbolos.
        .plugin(tauri_plugin_vsk_journal::init())
        .plugin(tauri_plugin_vsk_contextual_menu::init())
        .plugin(tauri_plugin_i18n_vsk::init_with_path(
            Some(default_locale()),
            locales_dir(),
        ));

    // Instancia única **siempre**, después del diario (que instala el gancho de
    // pánico): una segunda invocación no levanta otro backend. En modo normal crea
    // una ventana nueva reusando este proceso; en overlay mantiene el toggle del
    // desplegable. Antes vivía dentro del `if is_overlay`, y por eso la terminal
    // normal levantaba un proceso entero por ventana.
    //
    // Implementación propia (ver `instancia_unica`): forwardea el entorno de quien
    // invocó además de `argv` y `cwd`, cosa que el plugin de Tauri no hace, para
    // que un `-e` de una ventana nueva corra con el PATH y la configuración de su
    // lanzador y no con los del backend residente.
    builder = builder.plugin(crate::instancia_unica::init());

    // Cerrar una ventana cierra sus sesiones, pero no el backend: las demás
    // ventanas siguen. El botón del sistema no pasa por el store del frontend,
    // así que el cierre por label de la ventana vive en el backend.
    builder = builder.on_window_event(|window, event| {
        if let tauri::WindowEvent::Destroyed = event {
            crate::commands::close_sessions_for_window(
                window.app_handle(),
                window.label().to_string(),
            );
        }
    });

    if is_overlay {
        builder = builder.setup(|app| {
            let window = app
                .get_webview_window("main")
                .ok_or("main window not found")?;

            if let Ok(gtk_tauri_win) = window.gtk_window() {
                use gtk::prelude::*;
                use gtk_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

                // Compute logical dimensions
                let (w, h, logical_width) = if let Some(monitor) = window.primary_monitor()? {
                    let phys = monitor.size();
                    let scale = window.scale_factor()?;
                    let lw = (phys.width as f64 / scale) as i32;
                    let lh = (phys.height as f64 / scale) as i32;
                    let w = (lw as f64 * 2.0 / 3.0) as i32;
                    let h = (lh as f64 / 3.0).max(150.0) as i32;
                    (w, h, lw)
                } else {
                    (800, 300, 800)
                };

                // Create a fresh GTK window for layer-shell
                let layer_win = gtk::Window::new(gtk::WindowType::Toplevel);
                layer_win.set_decorated(false);
                layer_win.set_default_size(w, h);
                layer_win.set_size_request(w, h);

                // Configure layer-shell
                layer_win.init_layer_shell();
                layer_win.set_namespace("vasak-terminal");
                layer_win.set_layer(Layer::Overlay);
                layer_win.set_anchor(Edge::Bottom, true);
                layer_win.set_anchor(Edge::Left, true);
                layer_win.set_anchor(Edge::Right, true);
                layer_win.set_exclusive_zone(0);
                let margin = (logical_width - w) / 2;
                layer_win.set_layer_shell_margin(Edge::Left, margin);
                layer_win.set_layer_shell_margin(Edge::Right, margin);
                layer_win.set_keyboard_mode(KeyboardMode::OnDemand);

                // RGBA visual + transparent background so the webview's
                // rounded‑corner CSS shows through at the window level
                if let Some(screen) = gtk::gdk::Screen::default() {
                    if let Some(visual) = screen.rgba_visual() {
                        layer_win.set_visual(Some(&visual));
                    }
                    let provider = gtk::CssProvider::new();
                    provider
                        .load_from_data(b"window { background: transparent; }")
                        .ok();
                    gtk::StyleContext::add_provider_for_screen(
                        &screen,
                        &provider,
                        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                    );
                }

                // Reparent the WebKitWebView from the xdg window into the
                // layer-shell window
                if let Some(child) = gtk_tauri_win.child() {
                    if let Ok(container) = child.dynamic_cast::<gtk::Container>() {
                        if let Some(webview) = container.children().first() {
                            container.remove(webview);
                            layer_win.add(webview);
                            gtk_tauri_win.hide();

                            crate::commands::OVERLAY_WIN.with(|win| {
                                *win.borrow_mut() = Some(layer_win);
                            });
                            eprintln!(
                                "[overlay] reparented webview: \
                                     {}x{} margin={}",
                                w, h, margin
                            );
                        } else {
                            eprintln!("[overlay] no children in container");
                        }
                    } else {
                        eprintln!("[overlay] child is not a Container");
                    }
                } else {
                    eprintln!("[overlay] no child in Tauri window");
                }
            }

            Ok(())
        });
    } else {
        builder = builder.setup(|app| {
            if let Some(window) = app.get_webview_window("main") {
                window.show()?;
            }
            Ok(())
        });
    }

    builder
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Directorio temporal propio (no hay `tempfile`): único por prueba y proceso.
    struct Temporal(PathBuf);

    impl Temporal {
        fn nuevo(nombre: &str) -> Self {
            let ruta =
                env::temp_dir().join(format!("vasak-terminal-{nombre}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&ruta);
            fs::create_dir_all(&ruta).unwrap();
            Temporal(ruta)
        }
    }

    impl Drop for Temporal {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn args(valores: &[&str]) -> Vec<String> {
        valores.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn un_directorio_relativo_se_resuelve_contra_la_base_y_no_contra_el_cwd_del_proceso() {
        let tmp = Temporal::nuevo("relativo");
        fs::create_dir_all(tmp.0.join("proyecto")).unwrap();

        let comando = startup_command_de(&args(&["proyecto"]), &tmp.0);

        let esperado = format!("cd '{}'\n", tmp.0.join("proyecto").to_string_lossy());
        assert_eq!(comando, Some(esperado));
    }

    #[test]
    fn un_directorio_absoluto_no_se_toca_aunque_la_base_sea_otra() {
        let tmp = Temporal::nuevo("absoluto");
        let otra_base = Temporal::nuevo("otra-base");

        let comando = startup_command_de(&args(&[&tmp.0.to_string_lossy()]), &otra_base.0);

        assert_eq!(comando, Some(format!("cd '{}'\n", tmp.0.to_string_lossy())));
    }

    #[test]
    fn un_guion_sh_se_corre_con_su_interprete() {
        let tmp = Temporal::nuevo("guion");
        fs::write(tmp.0.join("hola.sh"), "echo hola\n").unwrap();

        let comando = startup_command_de(&args(&["hola.sh"]), &tmp.0).unwrap();

        let ruta = tmp.0.join("hola.sh");
        assert_eq!(comando, format!("sh '{}'\n", ruta.to_string_lossy()));
    }

    #[test]
    fn una_ruta_inexistente_no_da_comando_de_arranque() {
        let tmp = Temporal::nuevo("inexistente");

        assert_eq!(startup_command_de(&args(&["no-existe"]), &tmp.0), None);
        assert_eq!(startup_command_de(&[], &tmp.0), None);
    }

    #[test]
    fn el_primer_argumento_que_existe_decide() {
        let tmp = Temporal::nuevo("primero");
        fs::create_dir_all(tmp.0.join("a")).unwrap();

        let comando = startup_command_de(&args(&["--flag", "a"]), &tmp.0);

        assert_eq!(
            comando,
            Some(format!("cd '{}'\n", tmp.0.join("a").to_string_lossy()))
        );
    }

    fn entorno_con_path(path: &str) -> Option<Vec<(String, String)>> {
        Some(vec![("PATH".to_string(), path.to_string())])
    }

    #[test]
    fn con_e_y_un_programa_del_path_forwardeado_no_hay_comando_de_arranque() {
        let tmp = Temporal::nuevo("intent-con-e");
        let entorno = entorno_con_path("/usr/bin:/bin");

        let intent = intent_de_invocacion(
            &args(&["vasak-terminal", "-e", "sh"]),
            tmp.0.clone(),
            entorno.clone(),
        );

        assert_eq!(intent.program, Some(vec!["sh".to_string()]));
        assert_eq!(intent.startup_command, None);
        assert_eq!(intent.startup_claim, None);
        assert_eq!(intent.env, entorno);
        assert_eq!(intent.cwd, Some(tmp.0.clone()));
    }

    #[test]
    fn sin_e_un_directorio_suelto_arma_el_comando_de_arranque() {
        let tmp = Temporal::nuevo("intent-sin-e");
        fs::create_dir_all(tmp.0.join("proyecto")).unwrap();
        let entorno = entorno_con_path("/usr/bin:/bin");

        let intent = intent_de_invocacion(
            &args(&["vasak-terminal", "proyecto"]),
            tmp.0.clone(),
            entorno,
        );

        assert_eq!(intent.program, None);
        assert_eq!(
            intent.startup_command,
            Some(format!(
                "cd '{}'\n",
                tmp.0.join("proyecto").to_string_lossy()
            ))
        );
        assert_eq!(intent.cwd, Some(tmp.0.clone()));
    }

    #[test]
    fn sin_entorno_forwardeado_usa_el_path_del_proceso_y_deja_env_vacio() {
        let tmp = Temporal::nuevo("intent-sin-entorno");
        fs::create_dir_all(tmp.0.join("carpeta")).unwrap();

        let intent =
            intent_de_invocacion(&args(&["vasak-terminal", "carpeta"]), tmp.0.clone(), None);

        assert_eq!(intent.env, None);
        assert_eq!(intent.program, None);
        assert!(intent.startup_command.is_some());
        assert_eq!(intent.cwd, Some(tmp.0.clone()));
    }

    #[test]
    fn un_argv_sin_argumentos_no_pide_programa_ni_comando_de_arranque() {
        let tmp = Temporal::nuevo("intent-argv-vacio");

        let intent = intent_de_invocacion(&args(&["vasak-terminal"]), tmp.0.clone(), None);

        assert_eq!(intent.program, None);
        assert_eq!(intent.startup_command, None);
        assert_eq!(intent.env, None);
    }
}
