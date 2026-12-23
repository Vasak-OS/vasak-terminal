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
    /// La llama una segunda invocación con su `argv` y su `cwd`. Su entorno se lee
    /// de `/proc/<pid>/environ` del **emisor autenticado** —el pid que el bus
    /// garantiza por las credenciales de la conexión, no el valor del cuerpo, que
    /// un par podría poner apuntando a otro proceso o a un número reusado—. El
    /// núcleo deja leer ese `/proc` sólo a procesos del mismo usuario, así que la
    /// exposición queda acotada al propio usuario. El `pid` del cuerpo se ignora;
    /// queda en la firma sólo por compatibilidad de wire con un residente viejo.
    ///
    /// Devuelve un error D-Bus si la ventana no se pudo abrir, para que la
    /// invocación que forwardeó no salga con éxito sin haber abierto ninguna.
    fn forward(
        &self,
        _pid: u32,
        argv: Vec<String>,
        cwd: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        // El pid atado a las credenciales del emisor, que sigue vivo y bloqueado en
        // esta llamada. Se deriva con una conexión D-Bus **aparte**: la llamada
        // anidada sobre la del object-server —la que sirve este handler— se
        // deadlockearía, porque el hilo que tendría que leer su respuesta es éste.
        let pid = pid_del_emisor(&header)?;
        let entorno = entorno_de_proceso(pid);
        let es_overlay = self.app.state::<crate::structs::AppState>().is_overlay;
        let accion = decidir_forward(es_overlay, &argv);
        let app = self.app.clone();

        // La ventana y el overlay son GTK: se tocan en el hilo principal, y
        // `OVERLAY_WIN` es un `thread_local` de ese hilo. Esta función corre en el
        // hilo de D-Bus; se espera el resultado por un canal para no reportar éxito
        // si la ventana no llegó a abrirse. Sin deadlock: el principal no espera a
        // este hilo, sólo corre el cierre encolado y responde.
        let (tx, rx) = std::sync::mpsc::channel();
        let app_cierre = app.clone();
        app.run_on_main_thread(move || {
            let resultado = match accion {
                AccionForward::AlternarOverlay => {
                    let _ = crate::commands::mostrar_overlay();
                    if let Some(window) = app_cierre.get_webview_window("main") {
                        let _ = window.emit("vterminal:toggle-overlay", ());
                    }
                    Ok(())
                }
                AccionForward::AbrirVentana => {
                    crate::abrir_ventana(&app_cierre, &argv, PathBuf::from(cwd), entorno)
                }
            };
            let _ = tx.send(resultado);
        })
        .map_err(|e| {
            zbus::fdo::Error::Failed(format!("no pude encolar en el hilo principal: {e}"))
        })?;

        match rx.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(mensaje)) => Err(zbus::fdo::Error::Failed(mensaje)),
            Err(_) => Err(zbus::fdo::Error::Failed(
                "el hilo principal no devolvió un resultado".into(),
            )),
        }
    }
}

/// El pid del emisor de una llamada, derivado de sus credenciales en el bus (no de
/// un valor del cuerpo, que un par podría falsear). Usa una conexión D-Bus
/// **aparte** —no la del object-server— para no deadlockear la llamada anidada.
fn pid_del_emisor(header: &zbus::message::Header<'_>) -> zbus::fdo::Result<u32> {
    let emisor = header
        .sender()
        .ok_or_else(|| zbus::fdo::Error::Failed("invocación sin emisor".into()))?;
    let conexion = Connection::session()
        .map_err(|e| zbus::fdo::Error::Failed(format!("sin bus de sesión: {e}")))?;
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conexion)
        .map_err(|e| zbus::fdo::Error::Failed(format!("sin proxy de D-Bus: {e}")))?;
    dbus.get_connection_unix_process_id(zbus::names::BusName::Unique(emisor.clone()))
}

/// Qué hace el residente con una invocación forwardeada.
#[derive(Debug, PartialEq, Eq)]
enum AccionForward {
    /// Alternar el desplegable (sólo en el proceso overlay).
    AlternarOverlay,
    /// Abrir una ventana nueva sobre este backend.
    AbrirVentana,
}

/// Decide la acción de una invocación forwardeada: alterna el desplegable sólo si
/// este proceso es el overlay y la invocación pidió `--overlay`. `--overlay` se lee
/// con el mismo parser que el resto —un `--overlay` después de un `-e` es del
/// programa, no nuestro—. Pura, para poder probar la decisión sin un `AppHandle`.
fn decidir_forward(es_overlay: bool, argv: &[String]) -> AccionForward {
    let pide_overlay = crate::argumentos::leer(argv.get(1..).unwrap_or(&[])).overlay;
    if es_overlay && pide_overlay {
        AccionForward::AlternarOverlay
    } else {
        AccionForward::AbrirVentana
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
            Err(zbus::Error::NameTaken) => match forwardear(&nombre, &ruta) {
                // El forward llegó y abrió la ventana: nada más que hacer acá.
                Ok(()) => {
                    app.cleanup_before_exit();
                    std::process::exit(0);
                }
                // Llegó pero el residente no pudo abrir la ventana: no se arranca
                // una instancia nueva —el primario sigue ahí—; se avisa y se sale
                // con error en vez de simular éxito.
                Err(ErrorForward::VentanaFallo(mensaje)) => {
                    eprintln!("[vasak-terminal] el backend no pudo abrir la ventana: {mensaje}");
                    app.cleanup_before_exit();
                    std::process::exit(1);
                }
                // No llegó: el primario pudo caerse; se reintenta tomar el nombre.
                Err(ErrorForward::NoEntregado) => {}
            },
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

/// Por qué no salió bien un forward.
#[derive(Debug, PartialEq, Eq)]
enum ErrorForward {
    /// El forward llegó y el residente lo rechazó: no pudo abrir la ventana. No se
    /// reintenta —el primario sigue vivo—; la invocación tiene que avisar y salir
    /// con código distinto de cero en vez de simular éxito sin ventana.
    VentanaFallo(String),
    /// No se pudo entregar: no hay bus, o el primario se cayó entre que vimos el
    /// nombre tomado y la llamada. Quien llama puede reintentar tomar el nombre.
    NoEntregado,
}

/// Le manda al backend que ya corre el `argv` y el `cwd` de esta invocación (y su
/// pid, que el residente ignora en favor del del emisor). `Err(VentanaFallo)` si el
/// residente corrió el método y no pudo abrir la ventana; `Err(NoEntregado)` si no
/// hubo a quién pasárselo.
fn forwardear(nombre: &str, ruta: &str) -> Result<(), ErrorForward> {
    let conexion = Connection::session().map_err(|_| ErrorForward::NoEntregado)?;
    let (pid, argv, cwd) = datos_de_forward();
    match conexion.call_method(
        Some(nombre),
        ruta,
        Some(INTERFAZ),
        "Forward",
        &(pid, argv, cwd),
    ) {
        Ok(_) => Ok(()),
        Err(zbus::Error::MethodError(nombre_error, detalle, _)) => {
            Err(clasificar_error_de_metodo(nombre_error.as_str(), detalle))
        }
        // No es un error del método: no hay bus, o el primario se cayó. No llegó.
        Err(_) => Err(ErrorForward::NoEntregado),
    }
}

/// Clasifica un `MethodError` del `Forward` por su nombre D-Bus. El residente
/// contesta `org.freedesktop.DBus.Error.Failed` cuando corrió el método pero no
/// pudo abrir la ventana; cualquier otro nombre —firma incompatible de un residente
/// viejo, método desconocido— no es eso, y se trata como no entregado para caer al
/// arranque normal en vez de abortar la invocación. Pura, para probar la
/// clasificación sin un bus.
fn clasificar_error_de_metodo(nombre: &str, detalle: Option<String>) -> ErrorForward {
    if nombre == "org.freedesktop.DBus.Error.Failed" {
        ErrorForward::VentanaFallo(
            detalle.unwrap_or_else(|| "la ventana no se pudo abrir".to_string()),
        )
    } else {
        ErrorForward::NoEntregado
    }
}

/// El pid, el `argv` y el `cwd` de este proceso, lo que se le manda al residente.
/// Separado del envío para poder probar el armado sin un bus.
fn datos_de_forward() -> (u32, Vec<String>, String) {
    let pid = std::process::id();
    let argv: Vec<String> = std::env::args().collect();
    let cwd = std::env::current_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    (pid, argv, cwd)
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
    use super::{
        datos_de_forward, decidir_forward, derivar_nombre_ruta, entorno_de_proceso,
        parsear_environ, AccionForward,
    };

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

    fn argv(partes: &[&str]) -> Vec<String> {
        partes.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn el_overlay_se_alterna_solo_en_el_proceso_overlay_que_lo_pide() {
        assert_eq!(
            decidir_forward(true, &argv(&["vasak-terminal", "--overlay"])),
            AccionForward::AlternarOverlay
        );
    }

    #[test]
    fn sin_overlay_en_el_proceso_se_abre_ventana_aunque_lo_pidan() {
        assert_eq!(
            decidir_forward(false, &argv(&["vasak-terminal", "--overlay"])),
            AccionForward::AbrirVentana
        );
    }

    #[test]
    fn sin_pedir_overlay_se_abre_ventana() {
        assert_eq!(
            decidir_forward(true, &argv(&["vasak-terminal"])),
            AccionForward::AbrirVentana
        );
    }

    #[test]
    fn un_overlay_despues_de_e_es_del_programa_y_no_alterna() {
        assert_eq!(
            decidir_forward(true, &argv(&["vasak-terminal", "-e", "htop", "--overlay"])),
            AccionForward::AbrirVentana
        );
    }

    #[test]
    fn los_datos_de_forward_son_los_de_este_proceso() {
        let (pid, argv, cwd) = datos_de_forward();
        assert_eq!(pid, std::process::id());
        assert!(!argv.is_empty());
        assert!(!cwd.is_empty());
        assert_eq!(
            cwd,
            std::env::current_dir().unwrap().to_string_lossy().as_ref()
        );
    }

    #[test]
    fn un_argv_vacio_no_alterna_el_overlay_y_abre_ventana() {
        assert_eq!(decidir_forward(true, &[]), AccionForward::AbrirVentana);
    }
}

#[cfg(test)]
mod pruebas_clasificar_error {
    use super::{clasificar_error_de_metodo, ErrorForward};

    #[test]
    fn un_failed_con_detalle_es_que_la_ventana_fallo_con_ese_mensaje() {
        assert_eq!(
            clasificar_error_de_metodo(
                "org.freedesktop.DBus.Error.Failed",
                Some("algo".to_string())
            ),
            ErrorForward::VentanaFallo("algo".to_string())
        );
    }

    #[test]
    fn un_failed_sin_detalle_usa_el_texto_por_defecto() {
        assert_eq!(
            clasificar_error_de_metodo("org.freedesktop.DBus.Error.Failed", None),
            ErrorForward::VentanaFallo("la ventana no se pudo abrir".to_string())
        );
    }

    #[test]
    fn un_metodo_desconocido_no_se_entrego() {
        assert_eq!(
            clasificar_error_de_metodo("org.freedesktop.DBus.Error.UnknownMethod", None),
            ErrorForward::NoEntregado
        );
    }

    #[test]
    fn una_firma_incompatible_de_un_residente_viejo_no_se_entrego() {
        assert_eq!(
            clasificar_error_de_metodo(
                "org.freedesktop.DBus.Error.InvalidArgs",
                Some("firma".to_string())
            ),
            ErrorForward::NoEntregado
        );
    }
}
