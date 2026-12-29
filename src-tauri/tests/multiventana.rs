//! Prueba de guardia de la multiventana sobre un solo backend (issue #71).
//!
//! No levanta Tauri ni un display: lee el fuente y verifica que el cableado que
//! hace que una segunda invocación abra una ventana nueva en el mismo proceso
//! —en lugar de otro backend— siga en su sitio, y que la intención de
//! lanzamiento se resuelva por ventana y no por un estado global.

use std::fs;
use std::path::PathBuf;

fn read_source(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("no se pudo leer {relative}: {err}"))
}

/// El cuerpo de la función `nombre` hasta la siguiente función de primer nivel.
fn cuerpo_de<'a>(fuente: &'a str, firma: &str) -> &'a str {
    let inicio = fuente
        .find(firma)
        .unwrap_or_else(|| panic!("no se encontró `{firma}`"));
    let resto = &fuente[inicio..];
    let fin = resto[firma.len()..]
        .find("\n}\n")
        .map(|i| i + firma.len())
        .unwrap_or(resto.len());
    &resto[..fin]
}

#[test]
fn la_instancia_unica_se_registra_fuera_del_modo_overlay() {
    let lib = read_source("src/lib.rs");

    assert!(
        !lib.contains("tauri_plugin_single_instance"),
        "el plugin ajeno se reemplazó por la instancia única propia"
    );
    let registro = lib
        .find("instancia_unica::init")
        .expect("falta registrar instancia_unica::init");
    let if_overlay = lib
        .find("if is_overlay {")
        .expect("falta el bloque `if is_overlay`");

    assert!(
        registro < if_overlay,
        "la instancia única debe registrarse antes (fuera) del `if is_overlay`, \
         si no la terminal normal levanta un proceso por ventana"
    );
}

#[test]
fn la_segunda_invocacion_abre_una_ventana_nueva_sobre_el_mismo_backend() {
    let lib = read_source("src/lib.rs");

    let abrir = cuerpo_de(&lib, "pub fn abrir_ventana");
    assert!(
        abrir.contains("WebviewWindowBuilder"),
        "abrir_ventana debe construir una WebviewWindow nueva"
    );
    assert!(
        abrir.contains("term-"),
        "las ventanas nuevas se llaman `term-<n>`"
    );
    let instancia = read_source("src/instancia_unica.rs");
    assert!(
        instancia.contains("crate::abrir_ventana(&app_cierre, &argv"),
        "el forward de instancia única debe llamar a abrir_ventana"
    );
}

#[test]
fn la_intencion_de_lanzamiento_se_siembra_antes_de_construir_la_ventana() {
    let lib = read_source("src/lib.rs");
    let abrir = cuerpo_de(&lib, "pub fn abrir_ventana");

    let siembra = abrir
        .find("mapa.insert")
        .expect("abrir_ventana debe sembrar el LaunchIntent por label");
    let construccion = abrir
        .find("WebviewWindowBuilder")
        .expect("falta WebviewWindowBuilder");

    assert!(
        siembra < construccion,
        "la intención se siembra antes de construir la ventana, así la primera \
         pestaña ya la encuentra"
    );
}

#[test]
fn el_overlay_solo_es_la_ventana_main() {
    let commands = read_source("src/commands.rs");
    let cuerpo = cuerpo_de(&commands, "pub fn is_overlay_mode");

    assert!(
        cuerpo.contains("webview.label() == \"main\""),
        "is_overlay_mode debe comparar el label con \"main\": las ventanas \
         `term-*` son siempre normales"
    );
    assert!(cuerpo.contains("state.is_overlay"));
}

#[test]
fn los_comandos_de_arranque_resuelven_por_el_label_de_la_ventana() {
    let commands = read_source("src/commands.rs");

    for firma in [
        "pub async fn async_create_shell",
        "pub async fn async_take_startup_command",
        "pub async fn async_confirm_startup_command_delivered",
    ] {
        let cuerpo = cuerpo_de(&commands, firma);
        assert!(
            cuerpo.contains("webview: tauri::WebviewWindow"),
            "{firma} debe recibir la ventana que lo invoca"
        );
        assert!(
            cuerpo.contains("webview.label()"),
            "{firma} debe resolver por el label de la ventana"
        );
        assert!(
            cuerpo.contains("state.launch"),
            "{firma} debe leer la intención de `state.launch` (por ventana)"
        );
    }

    assert!(
        !commands.contains("startup_command_state") && !commands.contains("state.comando"),
        "no debe quedar estado global de arranque: mezcla ventanas"
    );
}

#[test]
fn las_capabilities_cubren_las_ventanas_nuevas() {
    let caps = read_source("capabilities/default.json");

    assert!(
        caps.contains("\"term-*\""),
        "las capabilities deben incluir el glob `term-*`, o las ventanas nuevas \
         no pueden invocar comandos"
    );
}

#[test]
fn el_programa_de_e_se_saca_de_la_intencion_y_se_restaura_si_falla() {
    let commands = read_source("src/commands.rs");

    let crear = cuerpo_de(&commands, "pub async fn async_create_shell");
    assert!(
        crear.contains(".program.take()"),
        "el programa -e se saca (take) al leerlo: clonarlo deja que dos pestañas \
         simultáneas corran el mismo programa"
    );
    assert!(
        !crear.contains("program.clone()"),
        "no se debe volver a clonar el programa de la intención"
    );
    assert!(
        crear.contains("restaurar_programa("),
        "los caminos de error deben devolver el programa a la intención"
    );
    assert!(
        commands.contains("fn restaurar_programa"),
        "falta la función que devuelve el programa a la intención"
    );
}

#[test]
fn la_shell_arranca_en_el_cwd_de_quien_invoco() {
    let commands = read_source("src/commands.rs");

    let crear = cuerpo_de(&commands, "pub async fn async_create_shell");
    assert!(
        crear.contains("cmd.cwd("),
        "portable-pty no hereda el directorio: hay que aplicar cmd.cwd(..)"
    );
}

#[test]
fn el_overlay_de_la_segunda_invocacion_se_decide_con_el_parser() {
    let instancia = read_source("src/instancia_unica.rs");

    assert!(
        instancia.contains("argumentos::leer(") && instancia.contains(".overlay"),
        "el forward de instancia única debe decidir el overlay con argumentos::leer"
    );
    assert!(
        !instancia.contains("any(|a| a == \"--overlay\")"),
        "un `--overlay` después de `-e` es del programa: no se busca a pelo en argv"
    );
}

#[test]
fn cerrar_una_ventana_cierra_sus_sesiones_sin_matar_el_backend() {
    let lib = read_source("src/lib.rs");
    let commands = read_source("src/commands.rs");
    let structs = read_source("src/structs.rs");

    assert!(
        lib.contains("on_window_event"),
        "falta el manejador de eventos de ventana"
    );
    assert!(
        lib.contains("WindowEvent::Destroyed"),
        "las sesiones se cierran cuando la ventana se destruye"
    );
    assert!(
        lib.contains("close_sessions_for_window"),
        "el evento debe cerrar las sesiones de esa ventana"
    );

    let cierre = cuerpo_de(&commands, "pub fn close_sessions_for_window");
    assert!(
        cierre.contains("window_label"),
        "el cierre filtra las sesiones por la ventana dueña, no cierra todas"
    );

    assert!(
        structs.contains("pub window_label"),
        "TerminalSession debe guardar su ventana dueña"
    );

    let crear_sesion = cuerpo_de(&commands, "fn create_terminal_session");
    assert!(
        crear_sesion.contains("window_label: String"),
        "create_terminal_session debe recibir la ventana dueña de la sesión"
    );
    assert!(
        crear_sesion.contains("Some(window_label)"),
        "la sesión debe construirse ya con su ventana dueña"
    );

    let obtener = cuerpo_de(&commands, "async fn get_or_create_session");
    assert!(
        obtener.contains("window_label: &str"),
        "get_or_create_session debe recibir la ventana dueña"
    );
    assert!(
        obtener.contains("create_terminal_session(rows, cols, window_label"),
        "get_or_create_session debe pasar la ventana dueña al construir la sesión"
    );
}

#[test]
fn no_se_arranca_una_shell_si_la_ventana_ya_se_cerro() {
    let commands = read_source("src/commands.rs");

    // La sesión nace con su label: no hay un paso posterior que la deje sin dueño
    // en el mapa mientras corre la limpieza de la ventana.
    let crear_sesion = cuerpo_de(&commands, "fn create_terminal_session");
    assert!(
        crear_sesion.contains("window_label: String")
            && crear_sesion.contains("Some(window_label)"),
        "la sesión debe nacer con su ventana dueña"
    );

    let crear = cuerpo_de(&commands, "pub async fn async_create_shell");
    assert!(
        crear.contains("app.get_webview_window(&label)") && crear.contains(".is_none()"),
        "async_create_shell debe cortar si la ventana ya se destruyó antes de \
         que la sesión entrara al mapa"
    );
    assert!(
        crear.contains("cerrar_sesion_de(&session)"),
        "al cortar, debe cerrar la sesión recién creada para no dejar una shell viva"
    );
    assert!(
        crear.contains("Arc::ptr_eq(s, &session)"),
        "al cortar, sólo se saca del mapa el objeto adquirido: otra ventana pudo \
         reusar el id y su PTY no se toca"
    );
    assert!(
        !crear.contains("cerrar_sesion(&state"),
        "no se cierra por id: cerraría el reemplazo de otra ventana"
    );
}

#[test]
fn si_la_ventana_muere_al_arrancar_se_mata_el_hijo() {
    let commands = read_source("src/commands.rs");
    let crear = cuerpo_de(&commands, "pub async fn async_create_shell");

    // El pid se registra primero y recién después se lee `vivo`: es el orden que
    // hace que, frente a `cerrar_sesion` (que baja `vivo` antes de leer el pid),
    // al menos uno de los dos vea al otro.
    let registro = crear
        .find("*session.shell_pid.lock().await = Some(shell_pid);")
        .expect("async_create_shell debe registrar el pid de la shell");
    let tras_registro = &crear[registro..];

    let lectura = tras_registro
        .find("session.vivo.load(")
        .expect("tras registrar el pid se debe leer `vivo` para detectar el cierre");
    let desde_lectura = &tras_registro[lectura..];

    // El camino de «la ventana ya murió» termina devolviendo error.
    let fin = desde_lectura
        .find("return Err(")
        .expect("si la ventana murió, el arranque debe devolver error");
    let camino = &desde_lectura[..fin];

    assert!(
        camino.contains("iniciar_escalada(fd, shell_pid, starttime)"),
        "si la ventana murió mientras arrancaba, se debe terminar la shell recién \
         creada con la escalada por pidfd (SIGHUP y luego SIGKILL)"
    );
    assert!(
        !camino.contains("libc::kill("),
        "este camino no debe señalar por número de pid: sólo por la escalada, \
         inmune al reuso"
    );
    assert!(
        camino.contains(".wait()"),
        "el hijo se debe cosechar para no dejar un zombi"
    );
}

#[test]
fn async_create_shell_resuelve_el_programa_contra_el_cwd() {
    let comandos = read_source("src/commands.rs");
    let cuerpo = cuerpo_de(&comandos, "pub async fn async_create_shell");

    assert!(
        cuerpo.contains("CommandBuilder::new(resolver_programa("),
        "el comando debe construirse con resolver_programa, no con argv[0] crudo: \
         portable-pty no resuelve `subdir/tool` contra el cwd"
    );
}

/// `async_close_shell` no va acá: chequea y saca la sesión bajo un solo lock
/// (ver `cerrar_el_shell_comprueba_la_propiedad_y_saca_la_sesion_bajo_un_solo_lock`).
const COMANDOS_SOBRE_UNA_SESION: [&str; 3] = [
    "pub async fn async_write_to_pty",
    "pub async fn async_resize_pty",
    "pub async fn async_get_shell_status",
];

#[test]
fn get_owned_session_exige_que_la_ventana_sea_la_duena_de_la_sesion() {
    let commands = read_source("src/commands.rs");
    let cuerpo = cuerpo_de(&commands, "async fn get_owned_session");

    assert!(
        cuerpo.contains("webview_label: &str"),
        "el helper debe recibir el label de la webview invocante"
    );
    assert!(
        cuerpo.contains("get_session(state, session_id)"),
        "el helper debe resolver la sesión con get_session"
    );
    assert!(
        cuerpo.contains("window_label"),
        "el helper debe leer la dueña (`window_label`) de la sesión"
    );
    assert!(
        cuerpo.contains("es_duena(&duena, webview_label)"),
        "la dueña se debe comparar contra el label de la webview con es_duena"
    );
    let comparacion = cuerpo_de(&commands, "fn es_duena");
    assert!(
        comparacion.contains("== Some(webview_label)"),
        "es_duena debe comparar la dueña contra el label de la webview"
    );
    assert!(
        cuerpo.contains("return Err(") && cuerpo.contains("no pertenece a esta ventana"),
        "si la ventana no es la dueña el helper debe devolver Err"
    );
}

#[test]
fn los_comandos_pty_resuelven_la_sesion_con_chequeo_de_propiedad() {
    let commands = read_source("src/commands.rs");

    for firma in COMANDOS_SOBRE_UNA_SESION {
        let cuerpo = cuerpo_de(&commands, firma);
        assert!(
            cuerpo.contains("webview: tauri::WebviewWindow"),
            "{firma} debe recibir la ventana que lo invoca"
        );
        assert!(
            cuerpo.contains("get_owned_session(&state, session_id, webview.label())"),
            "{firma} debe resolver la sesión con get_owned_session y el label de la ventana"
        );
        assert!(
            !cuerpo.contains("get_session("),
            "{firma} no debe usar get_session crudo: una ventana tocaría el PTY de otra"
        );
    }
}

#[test]
fn cerrar_el_shell_comprueba_la_propiedad_y_saca_la_sesion_bajo_un_solo_lock() {
    let commands = read_source("src/commands.rs");
    let cuerpo = cuerpo_de(&commands, "pub async fn async_close_shell");

    let lock = cuerpo
        .find("state.sessions.lock()")
        .expect("async_close_shell debe tomar el lock de sesiones");
    let propiedad = cuerpo
        .find("es_duena(")
        .expect("async_close_shell debe comprobar la propiedad");
    let remove = cuerpo
        .find("sessions.remove(")
        .expect("async_close_shell debe sacar la sesión del mapa");
    let cierre = cuerpo
        .find("cerrar_sesion_de(")
        .expect("async_close_shell debe cerrar la sesión sacada");

    assert!(
        lock < propiedad && propiedad < remove && remove < cierre,
        "orden: lock, propiedad, remove, cierre"
    );
    assert!(
        cuerpo[propiedad..remove].contains("return Err("),
        "el error de propiedad debe cortar antes del remove"
    );
    assert_eq!(
        cuerpo.matches("sessions.lock()").count(),
        1,
        "chequeo y remove van bajo un solo lock"
    );
    assert!(
        !cuerpo.contains("get_owned_session(") && !cuerpo.contains(" cerrar_sesion("),
        "no se vuelve a chequear y cerrar por separado"
    );
}

#[test]
fn reusar_una_sesion_exige_ser_su_duena() {
    let commands = read_source("src/commands.rs");
    let cuerpo = cuerpo_de(&commands, "async fn get_or_create_session");

    let reuso = cuerpo
        .find("sessions.get(session_id)")
        .expect("falta el camino de reuso");
    let resto = &cuerpo[reuso..];
    let duena = resto
        .find("es_duena(")
        .expect("el reuso debe exigir la dueña");
    let devuelve = resto
        .find("return Ok(")
        .expect("el reuso devuelve la sesión");
    assert!(duena < devuelve, "la dueña se comprueba antes de devolver");
    assert!(
        resto[duena..devuelve].contains("no pertenece a esta ventana"),
        "si no es la dueña, error de propiedad"
    );
}

#[test]
fn sin_e_la_shell_sale_del_shell_forwardeado() {
    let commands = read_source("src/commands.rs");
    let cuerpo = cuerpo_de(&commands, "pub async fn async_create_shell");

    assert!(
        cuerpo.contains("shell_candidates_de(shell_de_entorno("),
        "con entorno forwardeado, los candidatos salen de su SHELL"
    );
    assert!(
        cuerpo.contains("None => shell_candidates()"),
        "sin entorno forwardeado se usa el del proceso"
    );
}

#[test]
fn forwardear_informa_y_la_segunda_invocacion_sale_cero_solo_si_llego() {
    let instancia = read_source("src/instancia_unica.rs");

    assert!(
        instancia.contains("fn forwardear(nombre: &str, ruta: &str) -> Result<(), ErrorForward>"),
        "forwardear debe devolver Result"
    );
    let tomar = cuerpo_de(&instancia, "fn tomar_o_forwardear");
    let tomado = tomar
        .find("zbus::Error::NameTaken")
        .expect("falta manejar NameTaken");
    let resto = &tomar[tomado..];
    let ok = resto.find("forwardear(").expect("se forwardea");
    let salida = resto.find("std::process::exit(0)").expect("sale con 0");
    assert!(
        resto[ok..salida].contains("Ok(()) =>"),
        "sólo sale con 0 si el forward llegó y abrió la ventana"
    );
    let fallo = resto
        .find("ErrorForward::VentanaFallo(")
        .expect("falta distinguir que la ventana falló");
    let salida_error = resto[fallo..]
        .find("std::process::exit(1)")
        .expect("si la ventana falló en el residente, sale con 1");
    assert!(
        !resto[fallo..fallo + salida_error].contains("exit(0)"),
        "un fallo al abrir la ventana no puede simular éxito"
    );
    assert!(
        tomar.contains("for _ in 0.."),
        "si el forward falla, reintenta"
    );
}

#[test]
fn el_teardown_senala_por_pidfd_y_solo_cae_a_proc_si_no_hay_pidfd() {
    let commands = read_source("src/commands.rs");

    let cierre = cuerpo_de(&commands, "async fn cerrar_sesion_de");
    let toma = cierre
        .find("shell_pidfd")
        .expect("cerrar_sesion_de debe tomar el pidfd de la sesión");
    let escalada = cierre
        .find("iniciar_escalada(fd, pid, starttime)")
        .expect("cerrar_sesion_de debe pasar el pidfd tomado a iniciar_escalada, no None");
    assert!(
        cierre[toma..].contains(".take()") && toma < escalada,
        "el pidfd se toma (take) antes de escalar: se mueve al hilo de escalada"
    );
    assert!(
        !cierre.contains("libc::kill("),
        "cerrar_sesion_de no debe señalar por número de pid: un pid reusado por el \
         núcleo recibiría la señal de un proceso ajeno"
    );

    let inicio = cuerpo_de(&commands, "fn iniciar_escalada");
    let por_pidfd = inicio
        .find("Some(fd)")
        .expect("iniciar_escalada debe tener la rama con pidfd");
    let fallback = inicio
        .find("None =>")
        .expect("iniciar_escalada debe tener el fallback sin pidfd");
    assert!(
        inicio[por_pidfd..fallback].contains("escalar_teardown(")
            && !inicio[por_pidfd..fallback].contains("libc::kill("),
        "con pidfd se escala por escalar_teardown, sin kill por número"
    );
    let chequeo = inicio[fallback..]
        .find("es_nuestra_shell(")
        .expect("el fallback debe comprobar es_nuestra_shell antes del SIGHUP");
    let kill = inicio[fallback..]
        .find("libc::kill(")
        .expect("el fallback debe mandar el SIGHUP al grupo");
    assert!(
        chequeo < kill,
        "en el fallback el libc::kill va guardado por es_nuestra_shell"
    );
    assert_eq!(
        inicio.matches("libc::kill(").count(),
        1,
        "no debe haber otro kill sin guardar"
    );

    let escalar = cuerpo_de(&commands, "fn escalar_teardown");
    assert!(
        escalar.contains("libc::SIGHUP") && escalar.contains("libc::SIGKILL"),
        "escalar_teardown manda SIGHUP y escala a SIGKILL si el job lo ignora"
    );
    assert!(
        escalar.contains("senalar_pidfd(") && !escalar.contains("libc::kill("),
        "la escalada señala por pidfd, inmune al reuso de pid"
    );
    let senalar = cuerpo_de(&commands, "fn senalar_pidfd");
    assert!(
        senalar.contains("SYS_pidfd_send_signal"),
        "senalar_pidfd usa pidfd_send_signal"
    );

    let hijo = cuerpo_de(&commands, "fn es_nuestra_shell");
    assert!(
        hijo.contains("std::process::id()") && hijo.contains("ppid_de_stat("),
        "es_nuestra_shell compara el PPID de /proc/<pid>/stat con el pid propio"
    );
    assert!(
        hijo.contains("starttime_de_stat("),
        "es_nuestra_shell compara además el starttime: un pid reusado por el \
         núcleo tiene otro"
    );
}

#[test]
fn el_teardown_vive_solo_en_cerrar_sesion_de_y_no_hay_cierre_por_id() {
    let commands = read_source("src/commands.rs");

    assert!(
        !commands.contains("async fn cerrar_sesion("),
        "no debe haber un cierre por id: cada camino cierra su propio objeto"
    );
    let cierre = cuerpo_de(&commands, "async fn cerrar_sesion_de");
    assert!(
        cierre.contains("iniciar_escalada(fd, pid, starttime)"),
        "el teardown vive en cerrar_sesion_de, que escala por pidfd"
    );
}

#[test]
fn el_cierre_por_ventana_saca_del_mapa_y_cierra_esas_mismas_sesiones() {
    let commands = read_source("src/commands.rs");

    let cierre = cuerpo_de(&commands, "pub fn close_sessions_for_window");
    assert!(
        cierre.contains("sessions.remove("),
        "debe sacar del mapa, bajo el mismo lock, las sesiones de la ventana"
    );
    assert!(
        cierre.contains("cerrar_sesion_de("),
        "debe cerrar las instancias ya sacadas del mapa"
    );
    assert!(
        !cierre.contains("cerrar_sesion("),
        "no debe volver a buscar por id: un id reusado cerraría la sesión de otra ventana"
    );
    assert!(
        cierre.contains("es_duena("),
        "el filtro es por ventana dueña"
    );
}

#[test]
fn el_overlay_solo_se_controla_desde_la_ventana_main() {
    let commands = read_source("src/commands.rs");

    for firma in ["pub fn show_overlay(", "pub fn hide_overlay("] {
        let cuerpo = cuerpo_de(&commands, firma);
        assert!(
            cuerpo.contains("webview: tauri::WebviewWindow"),
            "{firma} debe recibir la webview que invoca"
        );
        assert!(
            cuerpo.contains("exigir_ventana_overlay("),
            "{firma} debe pasar por exigir_ventana_overlay"
        );
    }

    let exigir = cuerpo_de(&commands, "fn exigir_ventana_overlay");
    assert!(
        exigir.contains("label()") && exigir.contains("\"main\""),
        "exigir_ventana_overlay compara el label con `main`"
    );
    assert!(exigir.contains("Err("), "otra ventana recibe un error");
}

#[test]
fn la_segunda_invocacion_llama_al_overlay_interno_y_no_al_comando() {
    let instancia = read_source("src/instancia_unica.rs");

    assert!(
        instancia.contains("commands::mostrar_overlay()"),
        "el forward de instancia única debe usar la función interna"
    );
    assert!(
        !instancia.contains("commands::show_overlay("),
        "el comando exige una webview; el forward no tiene ninguna"
    );
}

#[test]
fn abrir_ventana_usa_el_path_forwardeado_para_resolver_el_programa() {
    let lib = read_source("src/lib.rs");
    let abrir = cuerpo_de(&lib, "pub fn abrir_ventana");
    let intent = cuerpo_de(&lib, "fn intent_de_invocacion");

    assert!(
        abrir.contains("entorno: Option<Vec<(String, String)>>"),
        "abrir_ventana debe recibir el entorno forwardeado"
    );
    assert!(
        abrir.contains("intent_de_invocacion("),
        "abrir_ventana delega el cálculo de la intención"
    );
    let abrir = intent;
    assert!(
        abrir.contains("rutas_de_entorno("),
        "el PATH forwardeado se parte con rutas_de_entorno"
    );
    assert!(
        abrir.contains("leer_en_con_rutas("),
        "el programa de -e se resuelve contra el PATH de quien invocó"
    );
    assert!(
        abrir.contains("env: entorno"),
        "el entorno se guarda en el LaunchIntent de la ventana"
    );
}

#[test]
fn la_shell_aplica_el_entorno_forwardeado_al_comando() {
    let commands = read_source("src/commands.rs");
    let crear = cuerpo_de(&commands, "pub async fn async_create_shell");

    assert!(
        crear.contains("intent.env"),
        "el entorno se lee de la intención de la ventana"
    );
    let bloque = crear
        .find("if let Some(env) = &entorno")
        .expect("falta aplicar el entorno forwardeado cuando existe");
    assert!(
        crear[bloque..].contains("aplicar_entorno(&mut cmd"),
        "el entorno forwardeado se aplica al comando"
    );
    let aplicar = cuerpo_de(&commands, "fn aplicar_entorno");
    assert!(
        aplicar.contains("cmd.env_clear()"),
        "se parte de un entorno vacío: el del backend no debe filtrarse"
    );
    assert!(
        aplicar.contains("cmd.env("),
        "cada par forwardeado se aplica al comando"
    );
}

#[test]
fn el_launch_intent_lleva_el_entorno() {
    let structs = read_source("src/structs.rs");
    let intent = cuerpo_de(&structs, "pub struct LaunchIntent");

    assert!(
        intent.contains("env: Option<Vec<(String, String)>>"),
        "LaunchIntent debe llevar el entorno del lanzador"
    );
}

#[test]
fn el_forward_lee_el_entorno_del_lanzador_y_salta_al_hilo_principal() {
    let instancia = read_source("src/instancia_unica.rs");
    let forward = cuerpo_de(&instancia, "fn forward(");

    assert!(
        forward.contains("entorno_de_proceso(pid)"),
        "forward debe leer el entorno del pid que invoca"
    );
    assert!(
        instancia.contains("/proc/{pid}/environ"),
        "el entorno sale de /proc/<pid>/environ"
    );
    assert!(
        forward.contains("run_on_main_thread"),
        "la ventana y el overlay son GTK: se tocan en el hilo principal"
    );
    let lectura = forward.find("entorno_de_proceso(pid)").unwrap();
    let salto = forward.find("run_on_main_thread").unwrap();
    assert!(lectura < salto, "el entorno se lee antes de saltar de hilo");
}

#[test]
fn la_segunda_invocacion_sale_del_proceso_si_el_nombre_ya_esta_tomado() {
    let instancia = read_source("src/instancia_unica.rs");
    let tomar = cuerpo_de(&instancia, "fn tomar_o_forwardear");

    let tomado = tomar
        .find("zbus::Error::NameTaken")
        .expect("falta manejar NameTaken");
    let resto = &tomar[tomado..];
    assert!(
        resto.contains("forwardear("),
        "se forwardea a la instancia viva"
    );
    assert!(
        resto.contains("std::process::exit(0)"),
        "la segunda invocación termina: no levanta otro backend"
    );
    assert!(
        instancia.contains("pub fn init() -> TauriPlugin<Wry>"),
        "falta el plugin que instala la instancia única"
    );
}

#[test]
fn el_forward_lee_el_entorno_del_emisor_autenticado_y_no_del_pid_del_cuerpo() {
    let instancia = read_source("src/instancia_unica.rs");

    let forward = cuerpo_de(&instancia, "    fn forward(");
    assert!(
        forward.contains("pid_del_emisor(&header)"),
        "el pid sale del emisor autenticado del bus, no de lo que declara el cuerpo"
    );
    assert!(
        forward.contains("_pid: u32") && !forward.contains("entorno_de_proceso(_pid)"),
        "el pid del cuerpo se ignora: queda sólo por compatibilidad de wire"
    );
    let emisor = cuerpo_de(&instancia, "fn pid_del_emisor");
    assert!(
        emisor.contains("get_connection_unix_process_id("),
        "el pid del emisor se pide al bus"
    );
}
