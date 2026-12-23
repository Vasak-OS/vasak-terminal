//! Instancia única propia.
//!
//! Una segunda invocación de `vasak-terminal` no levanta otro backend: le pasa su
//! línea de comandos, su `cwd` **y su entorno** al proceso que ya está corriendo,
//! que abre la ventana nueva, y sale.
//!
//! Reemplaza a `tauri-plugin-single-instance`, que forwardea sólo `argv` y `cwd`.
//! Sin el entorno, un `-e` de una ventana nueva corría con el PATH, el SHELL y la
//! configuración del backend residente —no los de quien la lanzó—: un programa en
//! el PATH del lanzador podía no encontrarse, o resolverse a otro binario. Acá el
//! residente lee el entorno del lanzador de `/proc/<pid>/environ` —sigue vivo,
//! bloqueado en la llamada D-Bus— y arranca la shell con él.

use std::path::PathBuf;
use std::sync::OnceLock;

use tauri::plugin::{self, TauriPlugin};
use tauri::{AppHandle, Emitter, Manager, Wry};
use zbus::{blocking::Connection, interface};

/// La interfaz D-Bus del forward.
const INTERFAZ: &str = "org.vasakos.Terminal.SingleInstance";

/// Mantiene viva la conexión dueña del nombre D-Bus mientras el proceso corre: si
/// se soltara, se liberaría el nombre y se dejaría de ser la instancia única. Al
/// salir el proceso, el bus lo libera solo.
static DUENA: OnceLock<Connection> = OnceLock::new();

struct Servicio {
    app: AppHandle,
}

#[interface(name = "org.vasakos.Terminal.SingleInstance")]
impl Servicio {
    /// La llama una segunda invocación con su pid, su `argv` y su `cwd`. El pid es
    /// el del proceso que invoca, sobre el bus de sesión del mismo usuario; su
    /// entorno se lee de `/proc/<pid>/environ`, que el núcleo deja leer sólo al
    /// dueño del proceso, así que la exposición queda acotada al propio usuario.
    fn forward(&self, pid: u32, argv: Vec<String>, cwd: String) {
        // Mientras quien invocó sigue bloqueado en esta llamada, su `/proc` está
        // disponible. Se lee acá, en el hilo de D-Bus, antes de saltar al
        // principal.
        let entorno = entorno_de_proceso(pid);
        let app = self.app.clone();
        let app_principal = app.clone();

        // La ventana y el overlay son GTK: se tocan en el hilo principal. Esta
        // función corre en el hilo de D-Bus, y además `OVERLAY_WIN` es un
        // `thread_local` del hilo principal, donde se arma el desplegable.
        let _ = app_principal.run_on_main_thread(move || {
            // `--overlay` se lee con el mismo parser que el resto: un `--overlay`
            // después de un `-e` es del programa, no nuestro.
            let pide_overlay = crate::argumentos::leer(argv.get(1..).unwrap_or(&[])).overlay;
            if app.state::<crate::structs::AppState>().is_overlay && pide_overlay {
                let _ = crate::commands::mostrar_overlay();
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.emit("vterminal:toggle-overlay", ());
                }
                return;
            }
            crate::abrir_ventana(&app, &argv, PathBuf::from(cwd), entorno);
        });
    }
}

/// El entorno de un proceso, leído de `/proc/<pid>/environ`. `None` si no se puede
/// leer: el llamador cae al entorno del backend, como antes.
fn entorno_de_proceso(pid: u32) -> Option<Vec<(String, String)>> {
    let bytes = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(parsear_environ(&bytes))
}

/// Parte `KEY=VALUE\0KEY=VALUE\0…` —el formato de `/proc/<pid>/environ`— en pares.
/// Ignora los registros vacíos, los que no tienen `=` y los de clave vacía. Los
/// bytes no-UTF8 se reemplazan: el entorno de una shell es texto.
fn parsear_environ(bytes: &[u8]) -> Vec<(String, String)> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|registro| !registro.is_empty())
        .filter_map(|registro| {
            let texto = String::from_utf8_lossy(registro);
            let (clave, valor) = texto.split_once('=')?;
            if clave.is_empty() {
                return None;
            }
            Some((clave.to_string(), valor.to_string()))
        })
        .collect()
}

/// El nombre y la ruta D-Bus, derivados del identificador de la app. Los mismos
/// que usaba el plugin, para que una instancia vieja y una nueva se reconozcan.
fn nombre_y_ruta(app: &AppHandle) -> (String, String) {
    derivar_nombre_ruta(&app.config().identifier)
}

/// La derivación en sí, pura, para poder probarla sin un `AppHandle`.
fn derivar_nombre_ruta(identifier: &str) -> (String, String) {
    let nombre = format!("{identifier}.SingleInstance");
    let mut ruta = nombre.replace('.', "/").replace('-', "_");
    if !ruta.starts_with('/') {
        ruta = format!("/{ruta}");
    }
    (nombre, ruta)
}

/// Construye la conexión que es dueña del nombre único, sirviendo el forward.
/// `Err(zbus::Error::NameTaken)` si el nombre ya está tomado —hay otra instancia—.
fn construir_duena(app: &AppHandle, nombre: &str, ruta: &str) -> Result<Connection, zbus::Error> {
    let servicio = Servicio { app: app.clone() };
    zbus::blocking::connection::Builder::session()?
        .name(nombre)?
        .replace_existing_names(false)
        .allow_name_replacements(false)
        .serve_at(ruta, servicio)?
        .build()
}

/// Intenta ser la instancia única. Si logra el nombre D-Bus, se queda sirviendo el
/// forward. Si ya está tomado, le forwardea esta invocación al que corre y termina
/// el proceso **sólo si el forward llegó**. Sin bus de sesión, arranca normal.
fn tomar_o_forwardear(app: &AppHandle) {
    let (nombre, ruta) = nombre_y_ruta(app);

    // Unos pocos intentos: si el primario muere entre que vemos el nombre tomado y
    // el forward, el forward no llega a nadie, así que volvemos a intentar tomar el
    // nombre —puede que ahora el primario seamos nosotros— en vez de salir 0 sin
    // haber abierto ninguna ventana.
    for _ in 0..5 {
        match construir_duena(app, &nombre, &ruta) {
            // Somos la instancia única: guardamos la conexión para no soltar el
            // nombre.
            Ok(conexion) => {
                let _ = DUENA.set(conexion);
                return;
            }
            // Ya hay una corriendo: le pasamos esta invocación. Salimos con éxito
            // sólo si el forward llegó; si falló, el primario pudo caerse y
            // reintentamos tomar el nombre.
            Err(zbus::Error::NameTaken) => {
                if forwardear(&nombre, &ruta).is_ok() {
                    app.cleanup_before_exit();
                    std::process::exit(0);
                }
            }
            Err(error) => {
                eprintln!("[vasak-terminal] bus de sesión no disponible, arranco normal: {error}");
                return;
            }
        }
    }

    eprintln!(
        "[vasak-terminal] no pude tomar el nombre único ni forwardear la invocación; arranco normal"
    );
}

/// Le manda al backend que ya corre el pid, el `argv` y el `cwd` de esta
/// invocación. `Err` si no hay a quién pasárselo (el primario se cayó, o no hay
/// bus): quien llama decide si reintenta tomar el nombre.
fn forwardear(nombre: &str, ruta: &str) -> Result<(), zbus::Error> {
    let conexion = Connection::session()?;

    let pid = std::process::id();
    let argv: Vec<String> = std::env::args().collect();
    let cwd = std::env::current_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();

    conexion.call_method(
        Some(nombre),
        ruta,
        Some(INTERFAZ),
        "Forward",
        &(pid, argv, cwd),
    )?;
    Ok(())
}

/// El plugin de Tauri que instala la instancia única. Va primero entre los
/// plugins: una segunda instancia tiene que detectarse antes del resto del
/// arranque.
pub fn init() -> TauriPlugin<Wry> {
    plugin::Builder::new("vasak-single-instance")
        .setup(|app, _api| {
            tomar_o_forwardear(app);
            Ok(())
        })
        .build()
}

#[cfg(test)]
mod pruebas {
    use super::{derivar_nombre_ruta, entorno_de_proceso, parsear_environ};

    fn par(clave: &str, valor: &str) -> (String, String) {
        (clave.to_string(), valor.to_string())
    }

    #[test]
    fn un_environ_normal_se_parte_en_pares() {
        assert_eq!(
            parsear_environ(b"PATH=/usr/bin\0SHELL=/bin/zsh\0HOME=/home/u\0"),
            vec![
                par("PATH", "/usr/bin"),
                par("SHELL", "/bin/zsh"),
                par("HOME", "/home/u"),
            ]
        );
    }

    #[test]
    fn un_valor_con_igual_adentro_se_conserva_entero() {
        assert_eq!(parsear_environ(b"FOO=a=b\0"), vec![par("FOO", "a=b")]);
    }

    #[test]
    fn un_registro_sin_igual_se_ignora() {
        assert_eq!(parsear_environ(b"SUELTO\0A=1\0"), vec![par("A", "1")]);
    }

    #[test]
    fn una_clave_vacia_se_ignora() {
        assert_eq!(parsear_environ(b"=x\0A=1\0"), vec![par("A", "1")]);
    }

    #[test]
    fn los_registros_vacios_se_ignoran() {
        assert_eq!(
            parsear_environ(b"A=1\0\0B=2\0\0"),
            vec![par("A", "1"), par("B", "2")]
        );
    }

    #[test]
    fn sin_bytes_no_hay_entorno() {
        assert!(parsear_environ(b"").is_empty());
    }

    #[test]
    fn el_nombre_y_la_ruta_salen_del_identificador() {
        assert_eq!(
            derivar_nombre_ruta("org.vasakos.terminal"),
            (
                "org.vasakos.terminal.SingleInstance".to_string(),
                "/org/vasakos/terminal/SingleInstance".to_string()
            )
        );
    }

    #[test]
    fn los_guiones_del_identificador_son_guion_bajo_en_la_ruta() {
        let (nombre, ruta) = derivar_nombre_ruta("org.vasak-os.mi-terminal");

        assert_eq!(nombre, "org.vasak-os.mi-terminal.SingleInstance");
        assert_eq!(ruta, "/org/vasak_os/mi_terminal/SingleInstance");
    }

    #[test]
    fn la_ruta_siempre_empieza_con_barra() {
        for identificador in ["a", "a.b", "org.x-y.z"] {
            let (_, ruta) = derivar_nombre_ruta(identificador);
            assert!(ruta.starts_with('/'), "ruta sin barra: {ruta}");
        }
    }

    #[test]
    fn el_entorno_del_propio_proceso_se_lee() {
        let entorno = entorno_de_proceso(std::process::id())
            .expect("el entorno del propio proceso debe poder leerse");

        assert!(!entorno.is_empty());
        if std::env::var_os("PATH").is_some() {
            assert!(entorno.iter().any(|(clave, _)| clave == "PATH"));
        }
    }

    #[test]
    fn un_pid_inexistente_no_tiene_entorno() {
        assert_eq!(entorno_de_proceso(u32::MAX), None);
    }
}
