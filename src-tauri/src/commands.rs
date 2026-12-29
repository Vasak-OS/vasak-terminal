pub mod webkit;

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde::Serialize;
use std::{
    env, fs,
    io::{Read, Write},
    path::Path,
    sync::Arc,
    thread,
};

use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::structs::{AppState, TerminalSession};

fn create_terminal_session(
    rows: u16,
    cols: u16,
    window_label: String,
) -> Result<Arc<TerminalSession>, String> {
    let pty_pair = native_pty_system()
        .openpty(PtySize {
            rows: rows.max(1),
            cols: cols.max(1),
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| err.to_string())?;

    let reader = pty_pair
        .master
        .try_clone_reader()
        .map_err(|err| err.to_string())?;

    let writer = pty_pair
        .master
        .take_writer()
        .map_err(|err| err.to_string())?;

    Ok(Arc::new(TerminalSession {
        pty_pair: tauri::async_runtime::Mutex::new(Some(pty_pair)),
        writer: tauri::async_runtime::Mutex::new(writer),
        reader: tauri::async_runtime::Mutex::new(Some(reader)),
        shell_started: tauri::async_runtime::Mutex::new(false),
        shell_pid: tauri::async_runtime::Mutex::new(None),
        shell_starttime: tauri::async_runtime::Mutex::new(None),
        shell_pidfd: tauri::async_runtime::Mutex::new(None),
        output: std::sync::Mutex::new(None),
        vivo: std::sync::atomic::AtomicBool::new(true),
        window_label: std::sync::Mutex::new(Some(window_label)),
    }))
}

/// Un hilo hace lectura bloqueante del PTY y manda los bytes tal cual por el
/// canal, y al final un evento de salida.
///
/// **Los bytes van crudos, sin base64.** Antes se codificaban acá y el frontend
/// los decodificaba con `atob` más un bucle por byte en JavaScript. Eso costaba
/// tres cosas: un tercio más de bytes en el IPC (8 KB de salida viajaban como
/// 10,9 KB), la serialización JSON de esa cadena en cada evento, y un
/// decodificado once veces más lento que el nativo —medido: 267 MB/s contra
/// 3117 MB/s—. Con un canal de Tauri los trozos de más de 1 KB viajan como
/// binario real por la vía de `fetch`, sin codificar nada.
///
/// Se sigue mandando el trozo entero y no texto decodificado: xterm.js
/// necesita los bytes para rearmar secuencias UTF-8 partidas entre trozos.
fn spawn_reader(
    app: AppHandle,
    session: Arc<TerminalSession>,
    session_id: String,
    mut reader: Box<dyn Read + Send>,
) {
    thread::spawn(move || {
        let exit_event = format!("pty://exit/{session_id}");
        let mut buf = [0u8; 8192];
        loop {
            if !session.vivo.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            match reader.read(&mut buf) {
                Ok(0) => break, // EOF: la shell cerró el PTY
                Ok(n) => {
                    // El canal se lee de la sesión en cada trozo, no se captura
                    // una vez: al remontarse la vista hay un canal nuevo y hay
                    // que escribir en ése. El candado está sin contención, así
                    // que cuesta nanosegundos por trozo.
                    let canal = match session.output.lock() {
                        Ok(guard) => guard.clone(),
                        Err(envenenado) => envenenado.into_inner().clone(),
                    };
                    let Some(canal) = canal else {
                        // Nadie escuchando todavía. Se descarta este trozo en
                        // lugar de acumularlo: la alternativa es un búfer que
                        // crece sin techo si la vista nunca vuelve.
                        continue;
                    };
                    if canal
                        .send(InvokeResponseBody::Raw(buf[..n].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = app.emit(&exit_event, ());
    });
}

#[derive(Serialize)]
pub struct ShellStatus {
    pub cwd: Option<String>,
    pub running_command: Option<String>,
}

fn default_shell_status() -> ShellStatus {
    ShellStatus {
        cwd: None,
        running_command: None,
    }
}

#[cfg(target_os = "linux")]
fn read_proc_stat_pgrp_tpgid(pid: u32) -> Option<(i32, i32)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_pgrp_tpgid(&stat)
}

/// Saca el grupo de procesos y el grupo en primer plano de `/proc/PID/stat`.
///
/// Separado de la lectura para poder probarlo, porque el formato tiene una
/// trampa: el segundo campo es el nombre del ejecutable entre paréntesis, y
/// **puede contener espacios y paréntesis**. Por eso se busca el *último* `)` y
/// no se parte por espacios desde el principio; un proceso llamado
/// `(raro) cosa)` rompería cualquier otra lectura.
#[cfg(target_os = "linux")]
fn parse_stat_pgrp_tpgid(stat: &str) -> Option<(i32, i32)> {
    let end = stat.rfind(')')?;
    let rest = stat.get(end + 2..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if fields.len() < 6 {
        return None;
    }

    let pgrp = fields.get(2)?.parse::<i32>().ok()?;
    let tpgid = fields.get(5)?.parse::<i32>().ok()?;
    Some((pgrp, tpgid))
}

#[cfg(target_os = "linux")]
fn read_proc_cmdline(pid: u32) -> Option<String> {
    let data = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    parse_cmdline(&data)
}

/// Largo máximo del comando que se muestra en la pestaña.
#[cfg(target_os = "linux")]
const CMDLINE_MAX: usize = 120;

/// Arma el comando visible a partir de `/proc/PID/cmdline`, que viene con los
/// argumentos separados por bytes nulos.
///
/// El recorte es por **caracteres y no por bytes**. Cortaba con
/// `&joined[..117]`, que paniquea si ese byte cae en medio de un carácter
/// UTF-8: bastaba un comando de 116 caracteres seguido de una `ñ` —una ruta con
/// acento, algo cotidiano— para tirar el hilo que atiende el estado de la
/// pestaña.
#[cfg(target_os = "linux")]
fn parse_cmdline(data: &[u8]) -> Option<String> {
    if data.is_empty() {
        return None;
    }

    let parts: Vec<String> = data
        .split(|b| *b == 0)
        .filter(|v| !v.is_empty())
        .map(|v| String::from_utf8_lossy(v).to_string())
        .collect();

    if parts.is_empty() {
        return None;
    }

    let joined = parts.join(" ");
    if joined.chars().count() > CMDLINE_MAX {
        let recortado: String = joined.chars().take(CMDLINE_MAX - 3).collect();
        return Some(format!("{recortado}..."));
    }
    Some(joined)
}

#[cfg(target_os = "linux")]
fn read_proc_comm(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

#[cfg(target_os = "linux")]
fn read_shell_status_linux(shell_pid: u32) -> ShellStatus {
    let cwd = fs::read_link(format!("/proc/{shell_pid}/cwd"))
        .ok()
        .map(|path| path.to_string_lossy().to_string());

    let (pgrp, tpgid) = match read_proc_stat_pgrp_tpgid(shell_pid) {
        Some(values) => values,
        None => {
            return ShellStatus {
                cwd,
                running_command: None,
            }
        }
    };

    // The controlling terminal's foreground process-group id (tpgid) equals the
    // pid of that group's leader. When it matches the shell's own group the
    // shell itself is in the foreground (no command running). Otherwise read
    // the foreground command directly — no full /proc scan needed.
    let running_command = if tpgid > 0 && tpgid != pgrp {
        read_proc_cmdline(tpgid as u32).or_else(|| read_proc_comm(tpgid as u32))
    } else {
        None
    };

    ShellStatus {
        cwd,
        running_command,
    }
}

async fn get_or_create_session(
    state: &State<'_, AppState>,
    session_id: &str,
    rows: u16,
    cols: u16,
    window_label: &str,
) -> Result<Arc<TerminalSession>, String> {
    let mut sessions = state.sessions.lock().await;

    if let Some(session) = sessions.get(session_id) {
        // Reusar una sesión existente también exige ser su dueña, bajo este mismo
        // candado: los demás comandos PTY ya lo exigen, pero sin esto una webview
        // con el id de otra ventana podía recrear la shell y, sobre todo, quedarse
        // con su canal de salida (se reemplaza más abajo). Los ids son UUID que no
        // se comparten entre ventanas; esto es una barrera de propiedad, no el
        // único obstáculo.
        let pertenece = {
            let duena = session
                .window_label
                .lock()
                .unwrap_or_else(|envenenado| envenenado.into_inner());
            es_duena(&duena, window_label)
        };
        if !pertenece {
            return Err(format!(
                "La sesión {session_id} no pertenece a esta ventana"
            ));
        }
        return Ok(Arc::clone(session));
    }

    // La sesión nace ya a nombre de su ventana, bajo este mismo candado con que
    // se inserta: así nunca está en el mapa sin dueño, y el cierre de la ventana
    // —que mira `window_label`— no puede saltearla por una carrera entre crearla
    // y asignarle el label.
    let new_session = create_terminal_session(rows, cols, window_label.to_string())?;
    sessions.insert(session_id.to_string(), Arc::clone(&new_session));
    Ok(new_session)
}

async fn get_session(
    state: &State<'_, AppState>,
    session_id: &str,
) -> Result<Arc<TerminalSession>, String> {
    let sessions = state.sessions.lock().await;
    sessions
        .get(session_id)
        .cloned()
        .ok_or_else(|| format!("Session not found: {}", session_id))
}

/// Resuelve la sesión y exige que la ventana invocante sea su dueña.
///
/// El backend es compartido entre ventanas —una sola instancia con varias
/// `WebviewWindow` sobre el mismo mapa de sesiones—. Sin este chequeo, una
/// webview que tuviera a mano el id de sesión de otra ventana podría escribir en
/// su PTY, redimensionarlo, consultarlo o cerrarlo. Los ids son UUID aleatorios
/// que no se comparten entre ventanas, así que esto es una barrera de propiedad,
/// no el único obstáculo. La dueña se fija al crear la sesión y nunca se
/// reasigna.
async fn get_owned_session(
    state: &State<'_, AppState>,
    session_id: &str,
    webview_label: &str,
) -> Result<Arc<TerminalSession>, String> {
    let session = get_session(state, session_id).await?;
    let pertenece = {
        let duena = session
            .window_label
            .lock()
            .unwrap_or_else(|envenenado| envenenado.into_inner());
        es_duena(&duena, webview_label)
    };
    if !pertenece {
        return Err(format!(
            "La sesión {session_id} no pertenece a esta ventana"
        ));
    }
    Ok(session)
}

/// ¿La sesión cuyo dueño registrado es `window_label` pertenece a la ventana
/// `webview_label`? Pura, para poder probar la regla de propiedad sin un runtime
/// de Tauri. Una sesión sin dueño (`None`) no pertenece a nadie.
fn es_duena(window_label: &Option<String>, webview_label: &str) -> bool {
    window_label.as_deref() == Some(webview_label)
}

/// Los candidatos a shell cuando no hay un `-e`: primero `$SHELL` si está, y
/// después los de siempre, sin repetir. Cada candidato es un `argv` de un solo
/// elemento, en orden de preferencia.
fn shell_candidates() -> Vec<Vec<String>> {
    shell_candidates_de(env::var("SHELL").ok())
}

/// El valor de `SHELL` en un entorno forwardeado, si lo trae. Para que una ventana
/// nueva abra la shell de quien la lanzó y no la del backend residente: aplicar el
/// entorno al hijo cambia su `$SHELL`, pero no qué binario se elige acá.
fn shell_de_entorno(entorno: &[(String, String)]) -> Option<String> {
    entorno
        .iter()
        .find(|(clave, _)| clave == "SHELL")
        .map(|(_, valor)| valor.clone())
}

/// Reemplaza el entorno de un comando por el forwardeado: limpia el del proceso
/// residente (`CommandBuilder` arranca con él) y pone el de quien lanzó, para que
/// PATH, SHELL y la configuración sean los suyos. Separado para poder probarlo sin
/// arrancar un PTY. El `TERM` lo pone quien llama, después, para que no se pierda.
fn aplicar_entorno(cmd: &mut CommandBuilder, entorno: &[(String, String)]) {
    cmd.env_clear();
    for (clave, valor) in entorno {
        cmd.env(clave, valor);
    }
}

/// El programa a ejecutar, resuelto contra el `cwd` de la ventana cuando es un
/// relativo con barra (`subdir/tool`, `./guion`).
///
/// `portable-pty` 0.9.0 sólo cuelga del `cwd` los relativos con prefijo `./` o
/// `../`; cualquier otro relativo con barra lo busca por PATH y no lo encuentra,
/// aunque exista en el directorio de invocación —que es justo lo que la
/// comprobación previa (`esta_disponible_en`) sí resolvió contra ese directorio,
/// con lo que pasaba el chequeo y fallaba al arrancar—. Un nombre pelado sin
/// barra sigue yendo por PATH; un absoluto queda igual.
fn resolver_programa(arg0: &str, cwd: Option<&std::path::Path>) -> std::ffi::OsString {
    if let Some(dir) = cwd {
        let ruta = std::path::Path::new(arg0);
        if arg0.contains('/') && ruta.is_relative() {
            return dir.join(ruta).into_os_string();
        }
    }
    std::ffi::OsString::from(arg0)
}

/// Lo mismo, con el valor de `$SHELL` por parámetro para poder probarlo sin
/// tocar el entorno del proceso.
fn shell_candidates_de(shell_env: Option<String>) -> Vec<Vec<String>> {
    let mut shells: Vec<String> = Vec::new();

    if let Some(shell_env) = shell_env {
        let shell_env = shell_env.trim();
        if !shell_env.is_empty() {
            shells.push(shell_env.to_string());
        }
    }

    for shell in ["/bin/bash", "/bin/sh", "bash", "sh"] {
        if !shells.iter().any(|s| s == shell) {
            shells.push(shell.to_string());
        }
    }

    shells.into_iter().map(|shell| vec![shell]).collect()
}

#[tauri::command]
// create a shell and add to it the $TERM env variable so we can use clear and other commands
pub async fn async_create_shell(
    app: AppHandle,
    webview: tauri::WebviewWindow,
    session_id: &str,
    rows: u16,
    cols: u16,
    on_output: Channel<InvokeResponseBody>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    // Qué ventana pide la shell: su programa `-e` y su comando de arranque viven
    // keyados por este label, no en un estado global del proceso.
    let label = webview.label().to_string();
    // La sesión queda a nombre de su ventana al construirla (ver
    // `get_or_create_session`), no en un paso posterior: si se asignara después,
    // una limpieza de la ventana que corriera en el medio la vería sin dueño y la
    // saltearía, y la shell quedaría viva sin ventana.
    let session = get_or_create_session(&state, session_id, rows, cols, &label).await?;

    // Y si la ventana ya se destruyó —su limpieza pudo correr entera antes de que
    // la sesión entrara al mapa—, no se arranca nada: se cierra la sesión recién
    // creada y se corta, para no dejar una shell sin ventana.
    if app.get_webview_window(&label).is_none() {
        // Cerrar **sólo el objeto que adquirimos**. Entre crear la sesión y acá,
        // otra ventana pudo sacar la nuestra del mapa e insertar un reemplazo bajo
        // el mismo id; sacar por id a secas cerraría el PTY de ese reemplazo ajeno.
        // Se saca del mapa únicamente si sigue siendo la nuestra, y se cierra la
        // nuestra en cualquier caso.
        {
            let mut sessions = state.sessions.lock().await;
            if sessions
                .get(session_id)
                .is_some_and(|s| Arc::ptr_eq(s, &session))
            {
                sessions.remove(session_id);
            }
        }
        cerrar_sesion_de(&session).await;
        return Err("La ventana se cerró antes de arrancar la shell".to_string());
    }

    // El canal se guarda antes de arrancar la shell, así que no hay ventana por
    // la que se pueda perder la primera salida. Antes esto dependía de que el
    // frontend se suscribiera a los eventos primero.
    {
        let mut salida = session
            .output
            .lock()
            .unwrap_or_else(|envenenado| envenenado.into_inner());
        *salida = Some(on_output);
    }

    // This command can be invoked more than once on remount/HMR.
    // If a shell already exists for this PTY, treat it as success — pero con el
    // canal ya reemplazado arriba, que es lo que hace que la vista remontada
    // vuelva a recibir la salida.
    {
        let mut shell_started = session.shell_started.lock().await;
        if *shell_started {
            return Ok(());
        }
        *shell_started = true;
    }

    // El programa que pidió `-e`, si lo pidió. Se **saca** (no se copia): así dos
    // pestañas que arrancan a la vez en la misma ventana no corren las dos el
    // mismo `-e`. Si el arranque falla, se devuelve a la intención más abajo, para
    // que el reintento del frontend lo vuelva a encontrar en lugar de caer a la
    // rama sin comando y abrir **una shell en lugar del programa pedido**. El
    // `cwd` de la ventana se **lee** y no se saca: vale para cada pestaña que
    // abra, y manda dónde arranca la shell.
    // El entorno se **lee** (no se saca): vale para cada pestaña que abra la
    // ventana, igual que el `cwd`. Sólo el programa `-e` se saca.
    let (pedido, cwd, entorno) = {
        let mut mapa = state.launch.lock().unwrap_or_else(|e| e.into_inner());
        match mapa.get_mut(&label) {
            Some(intent) => (
                intent.program.take(),
                intent.cwd.clone(),
                intent.env.clone(),
            ),
            None => (None, None, None),
        }
    };

    // Qué se va a correr, en orden de preferencia. Cada candidato es un `argv`
    // entero y no una cadena, así que los argumentos llegan tal cual se
    // escribieron: no hay comillas que poner ni que interpretar, y un nombre de
    // archivo con un espacio o un apóstrofo no se parte en dos.
    //
    // Con `-e` hay un solo candidato y no hay respaldo. Caer a la shell cuando
    // el programa no se puede ejecutar sería lo peor de los dos mundos: la
    // ventana se abre, parece que funcionó, y lo que se pidió no corrió nunca.
    let candidates: Vec<Vec<String>> = match &pedido {
        Some(argv) => vec![argv.clone()],
        // Sin `-e`, la shell por defecto: la del entorno forwardeado si lo hay
        // —la de quien lanzó la ventana—, si no la del proceso.
        None => match &entorno {
            Some(env) => shell_candidates_de(shell_de_entorno(env)),
            None => shell_candidates(),
        },
    };

    let mut spawn_errors: Vec<String> = Vec::new();

    for argv in candidates {
        let mut cmd = CommandBuilder::new(resolver_programa(argv[0].as_str(), cwd.as_deref()));
        for argumento in &argv[1..] {
            cmd.arg(argumento);
        }

        // El entorno de quien invocó, forwardeado. Para la ventana `main` es
        // `None`: hereda el del proceso, que ya es el de su lanzador.
        if let Some(env) = &entorno {
            aplicar_entorno(&mut cmd, env);
        }
        cmd.env("TERM", "xterm-256color");

        // Que la shell —y un `-e ./guion` relativo— arranque donde se invocó, no
        // en el directorio del backend que ya estaba corriendo.
        if let Some(dir) = &cwd {
            cmd.cwd(dir);
        }

        let generado = {
            let par = session.pty_pair.lock().await;
            let Some(par) = par.as_ref() else {
                restaurar_programa(&state, &label, &pedido);
                return Err("La sesión ya se cerró".to_string());
            };
            par.slave.spawn_command(cmd)
        };
        match generado {
            Ok(mut child) => {
                // Arrancó de verdad. El programa ya se sacó de la intención al
                // leerlo, así que no hay nada que limpiar y la pestaña siguiente
                // de esta ventana recibe su shell y no otra copia del programa.
                let pid = child.process_id();
                if let Some(shell_pid) = pid {
                    // El `starttime` y el `pidfd` se capturan acá, con el hijo
                    // todavía vivo y sin cosechar, así que `/proc/<shell_pid>` es sin
                    // duda el nuestro y `pidfd_open` toma un pid que no pudo reusarse.
                    // El `pidfd` identifica la encarnación sin leer `/proc` y sirve de
                    // objetivo inmune al reuso para el SIGHUP del cierre y la escalada;
                    // el `starttime` queda de respaldo si `pidfd_open` falla.
                    let starttime = starttime_de_proceso(shell_pid);
                    *session.shell_pid.lock().await = Some(shell_pid);
                    *session.shell_starttime.lock().await = starttime;
                    *session.shell_pidfd.lock().await = abrir_pidfd(shell_pid);
                }

                // Handshake con el cierre para la ventana que se destruye en pleno
                // arranque. `cerrar_sesion` pone `vivo=false` **antes** de leer el
                // pid; acá el pid se registra **antes** de leer `vivo`. Con eso, en
                // cualquier orden al menos uno ve al otro: o el cierre lee el pid y
                // termina la shell, o la terminamos nosotros acá. Sin esto, un cierre
                // que leyó el pid todavía vacío se saltaba el SIGHUP y dejaba el
                // proceso vivo sin ventana.
                if !session.vivo.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Some(shell_pid) = pid {
                        // Misma terminación que el cierre normal: SIGHUP y escalada a
                        // SIGKILL por el `pidfd` recién capturado, sin bloquear acá.
                        let fd = session.shell_pidfd.lock().await.take();
                        let starttime = *session.shell_starttime.lock().await;
                        iniciar_escalada(fd, shell_pid, starttime);
                    }
                    // Igual hay que cosecharlo para que no quede zombi.
                    thread::spawn(move || {
                        let _ = child.wait();
                    });
                    return Err("La ventana se cerró mientras arrancaba la shell".to_string());
                }

                let sesion_cosecha = session.clone();
                thread::spawn(move || {
                    let _ = child.wait();
                    // Cosechada la shell, su pid ya no identifica nada: se limpia
                    // para que un cierre tardío no intente señalar un número que el
                    // núcleo pudo reusar. El `pidfd` se suelta acá (su `OwnedFd`
                    // cierra el descriptor): si la shell salió sola, el cierre ya no
                    // tiene a quién escalar. `block_on` es seguro acá: es un hilo
                    // plano, no un worker del runtime async.
                    tauri::async_runtime::block_on(async move {
                        *sesion_cosecha.shell_pid.lock().await = None;
                        *sesion_cosecha.shell_starttime.lock().await = None;
                        *sesion_cosecha.shell_pidfd.lock().await = None;
                    });
                });
                // Start streaming PTY output to the frontend (push model).
                if let Some(reader) = session.reader.lock().await.take() {
                    spawn_reader(app.clone(), session.clone(), session_id.to_string(), reader);
                }
                return Ok(());
            }
            Err(err) => {
                spawn_errors.push(format!("{}: {}", argv.join(" "), err));
            }
        }
    }

    let mut shell_started = session.shell_started.lock().await;
    *shell_started = false;

    // Falló todo: devolver el programa a la ventana para que el reintento del
    // frontend lo encuentre y no abra una shell pelada en su lugar.
    restaurar_programa(&state, &label, &pedido);

    Err(format!(
        "No se pudo arrancar la sesión. Intentos: {}",
        spawn_errors.join(" | ")
    ))
}

/// Devuelve a la ventana el programa que se sacó para arrancar, cuando el
/// arranque falló: así el reintento del frontend lo vuelve a encontrar en lugar
/// de abrir una shell pelada. No pisa un programa que una invocación posterior
/// haya sembrado mientras tanto.
fn restaurar_programa(state: &AppState, label: &str, pedido: &Option<Vec<String>>) {
    let Some(argv) = pedido else {
        return;
    };
    let mut mapa = state.launch.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(intent) = mapa.get_mut(label) {
        if intent.program.is_none() {
            intent.program = Some(argv.clone());
        }
    }
}

#[tauri::command]
pub async fn async_write_to_pty(
    webview: tauri::WebviewWindow,
    session_id: &str,
    data: &str,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let session = get_owned_session(&state, session_id, webview.label()).await?;
    let mut writer = session.writer.lock().await;
    write!(writer, "{}", data).map_err(|err| err.to_string())?;
    writer.flush().map_err(|err| err.to_string())
}

fn is_process_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[tauri::command]
pub async fn async_resize_pty(
    webview: tauri::WebviewWindow,
    session_id: &str,
    rows: u16,
    cols: u16,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let session = get_owned_session(&state, session_id, webview.label()).await?;
    let par = session.pty_pair.lock().await;
    let Some(par) = par.as_ref() else {
        // La pestaña se cerró mientras llegaba el redimensionado.
        return Ok(());
    };
    let resize_result = par.master.resize(PtySize {
        rows,
        cols,
        ..Default::default()
    });

    resize_result.map_err(|err| err.to_string())
}

/// Gracia que se le da a la shell para irse sola con el SIGHUP antes de escalar a
/// SIGKILL. Corto deja a medio limpiar a un proceso que atrapa el SIGHUP para
/// guardar estado (la shell volcando su historial, un editor su buffer); largo
/// demora soltar el `pidfd` y el hilo de escalada. Dos segundos es el punto medio
/// convencional.
const GRACIA_ESCALADA: std::time::Duration = std::time::Duration::from_secs(2);

/// Cada cuánto se sondea si la shell sigue viva durante la gracia. Sondear en vez
/// de dormir la gracia entera deja que la escalada corte apenas la shell se va,
/// sin esperar los dos segundos completos.
const INTERVALO_SONDEO: std::time::Duration = std::time::Duration::from_millis(50);

/// Abre un `pidfd` del líder recién arrancado. Inmune al reuso: una vez abierto,
/// señalar por él alcanza exactamente a este proceso o devuelve `ESRCH` si ya
/// murió, nunca a un pid que el núcleo haya reciclado. `None` si `pidfd_open`
/// falla —kernel sin el syscall (< 5.3), descriptores agotados, un filtro seccomp—:
/// el llamador cae entonces al camino por `/proc`. Hay que abrirlo con el hijo
/// todavía sin cosechar, o el pid ya pudo reusarse.
fn abrir_pidfd(pid: u32) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    // SAFETY: `pidfd_open` no toca memoria del proceso; devuelve un fd nuevo o < 0.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0 as libc::c_uint) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` es un descriptor recién abierto y válido del que tomamos
    // propiedad; el `OwnedFd` lo cierra al dropearse.
    Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as std::os::fd::RawFd) })
}

/// Manda `sig` al proceso del `pidfd`. `true` si el núcleo la aceptó; `false` si el
/// proceso ya salió y fue cosechado (`ESRCH`) o el syscall falló. La señal `0` no
/// manda nada: sólo comprueba existencia.
fn senalar_pidfd(fd: &std::os::fd::OwnedFd, sig: libc::c_int) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: `fd` es un `pidfd` válido que poseemos; el `siginfo` nulo le pide al
    // núcleo que arme uno estándar; el flag reservado va en 0.
    let r = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            sig as libc::c_int,
            std::ptr::null_mut::<libc::siginfo_t>(),
            0 as libc::c_uint,
        )
    };
    r == 0
}

/// ¿El proceso del `pidfd` sigue vivo? Manda la señal `0` —que no entrega nada—,
/// atada a esta encarnación: devuelve `true` para el proceso vivo (o zombi aún sin
/// cosechar) y `false` una vez cosechado, nunca golpeando un pid reusado.
fn pidfd_vivo(fd: &std::os::fd::OwnedFd) -> bool {
    senalar_pidfd(fd, 0)
}

/// Núcleo sincrónico de la escalada del cierre, con la gracia inyectada para poder
/// probarlo con un valor corto. Manda SIGHUP por el `pidfd` (al líder, inmune al
/// reuso), sondea la vida del proceso hasta `gracia`, y si sigue vivo escala a
/// SIGKILL. Consume el `pidfd` (lo cierra al terminar). Devuelve si hizo falta el
/// SIGKILL —el job ignoró el SIGHUP—, para las pruebas.
fn escalar_teardown(
    fd: std::os::fd::OwnedFd,
    gracia: std::time::Duration,
    intervalo: std::time::Duration,
) -> bool {
    senalar_pidfd(&fd, libc::SIGHUP);
    let limite = std::time::Instant::now() + gracia;
    while std::time::Instant::now() < limite {
        if !pidfd_vivo(&fd) {
            // Se fue sola con el SIGHUP: nada que escalar.
            return false;
        }
        thread::sleep(intervalo);
    }
    if pidfd_vivo(&fd) {
        senalar_pidfd(&fd, libc::SIGKILL);
        true
    } else {
        false
    }
}

/// Termina la shell de una sesión que se cierra, sin bloquear al que cierra.
///
/// Con `pidfd` (camino normal): lanza un hilo aparte que hace la escalada SIGHUP →
/// gracia → SIGKILL por el `pidfd`, así el cierre retorna sin esperar la gracia. El
/// hilo se lleva sólo el `OwnedFd` —no la sesión—, que vive a lo sumo la gracia y
/// se cierra al salir el hilo. Sin `pidfd` (fallback, `pidfd_open` había fallado):
/// cae al comportamiento anterior —SIGHUP al grupo, gateado por la identidad de
/// `/proc`—, sin escalada, porque un SIGKILL al grupo por número no puede volverse
/// inmune al reuso.
fn iniciar_escalada(pidfd: Option<std::os::fd::OwnedFd>, pid: u32, starttime: Option<u64>) {
    match pidfd {
        Some(fd) => {
            thread::spawn(move || {
                escalar_teardown(fd, GRACIA_ESCALADA, INTERVALO_SONDEO);
            });
        }
        None => {
            if es_nuestra_shell(pid, starttime) {
                // SAFETY: `pid` salió de `process_id()` de este mismo hijo, y
                // `es_nuestra_shell` confirmó que sigue siendo esa encarnación.
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGHUP);
                }
            }
        }
    }
}

/// ¿El PID sigue siendo **nuestra** shell? Lee `/proc/<pid>/stat` una vez y exige
/// que el PPID sea el nuestro y —si se capturó al arrancar— que el `starttime`
/// coincida. El `starttime` distingue la encarnación: un pid cosechado que el
/// núcleo reusó para otro proceso tiene otro `starttime` y no pasa, aunque su PPID
/// también sea nuestro (otra shell nuestra que heredó el número). Sin `starttime`
/// capturado, cae al chequeo de PPID solo, como antes.
fn es_nuestra_shell(pid: u32, starttime: Option<u64>) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(contenido) => {
            if ppid_de_stat(&contenido) != Some(std::process::id()) {
                return false;
            }
            match starttime {
                Some(esperado) => starttime_de_stat(&contenido) == Some(esperado),
                None => true,
            }
        }
        // Si ya no está en /proc, murió y fue cosechado: nada que señalar.
        Err(_) => false,
    }
}

/// El `starttime` —campo 22 de `/proc/<pid>/stat`— de un proceso vivo. `None` si no
/// se puede leer.
fn starttime_de_proceso(pid: u32) -> Option<u64> {
    starttime_de_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// El `starttime` —campo 22— de una línea de `/proc/<pid>/stat`. Como en
/// `ppid_de_stat`, se parte después del último `)` para saltar el `comm`: a partir
/// de ahí los campos 3 a 22 son veinte valores separados por espacios, y el
/// `starttime` es el último de esos.
fn starttime_de_stat(contenido: &str) -> Option<u64> {
    let resto = contenido.rsplit_once(')')?.1;
    resto.split_whitespace().nth(19)?.parse().ok()
}

/// El PPID —4º campo— de una línea de `/proc/<pid>/stat`. El 2º campo, `comm`, va
/// entre paréntesis y puede traer espacios o paréntesis, así que se parte después
/// del último `)`: a partir de ahí quedan `state ppid …` separados por espacios.
fn ppid_de_stat(contenido: &str) -> Option<u32> {
    let resto = contenido.rsplit_once(')')?.1;
    let mut campos = resto.split_whitespace();
    campos.next()?; // state
    campos.next()?.parse().ok()
}

/// Cierra una sesión ya sacada del mapa: corta el lector, suelta el canal, manda
/// SIGHUP al grupo de la shell —si todavía es hija nuestra— y suelta el esclavo
/// del PTY.
async fn cerrar_sesion_de(sesion: &Arc<TerminalSession>) {
    // La bandera sola no alcanza: el lector está **ya** bloqueado en `read` y no
    // la consulta hasta que esa lectura devuelva. Sirve para que no arranque una
    // vuelta más, no para despertarlo.
    sesion
        .vivo
        .store(false, std::sync::atomic::Ordering::SeqCst);

    // Suelta el canal, así el lector no puede seguir escribiendo a una vista que
    // ya no existe.
    if let Ok(mut salida) = sesion.output.lock() {
        *salida = None;
    }

    // Termina la shell y lo que esté corriendo dentro. Por el `pidfd` del líder:
    // le manda SIGHUP y, si un job terco lo ignora y sigue vivo tras una gracia,
    // escala a SIGKILL —todo en un hilo aparte, sin bloquear este cierre—. Señalar
    // por el `pidfd` es inmune al reuso: alcanza a esta encarnación o da `ESRCH`,
    // nunca a un pid que el núcleo haya reciclado. Al grupo en primer plano lo
    // cubre igual el hangup del núcleo cuando se suelta el maestro (abajo), y bash
    // propaga el SIGHUP del líder a sus jobs. `take()` bajo el lock da propiedad
    // única del `pidfd`: si el reaper ya lo soltó, acá queda `None` y se cae al
    // SIGHUP al grupo gateado por `/proc`, sin doble señal.
    if let Some(pid) = *sesion.shell_pid.lock().await {
        let starttime = *sesion.shell_starttime.lock().await;
        let fd = sesion.shell_pidfd.lock().await.take();
        iniciar_escalada(fd, pid, starttime);
    }

    // Y **esto** es lo que despierta al lector: soltar el extremo esclavo del
    // PTY.
    //
    // Mientras el esclavo siga abierto en este proceso, el maestro no recibe
    // EOF aunque la shell haya muerto —hay otro descriptor con el otro lado
    // abierto—, así que la lectura bloqueada nunca vuelve y el hilo, el PtyPair
    // y sus descriptores quedan retenidos por cada pestaña cerrada. Soltar el
    // par cierra el esclavo, el maestro devuelve 0 y el hilo termina.
    drop(sesion.pty_pair.lock().await.take());
}

#[tauri::command]
pub async fn async_close_shell(
    webview: tauri::WebviewWindow,
    session_id: &str,
    state: State<'_, AppState>,
) -> Result<(), String> {
    // Exige propiedad y saca la sesión del mapa **bajo un solo lock**, y recién
    // después la cierra: una webview no cierra el PTY de otra ventana. Chequear y
    // sacar por separado dejaba una ventana en la que, entre el chequeo y el
    // `remove`, otra invocación de la misma ventana podía cerrar y recrear la
    // sesión con el mismo id, y este cierre terminaba sacando la nueva. El orden
    // de locks (`sessions` antes que `window_label`) es el de
    // `close_sessions_for_window`.
    let sesion = {
        let mut sessions = state.sessions.lock().await;
        let pertenece = sessions.get(session_id).is_some_and(|sesion| {
            let duena = sesion
                .window_label
                .lock()
                .unwrap_or_else(|envenenado| envenenado.into_inner());
            es_duena(&duena, webview.label())
        });
        if !pertenece {
            return Err(format!(
                "La sesión {session_id} no pertenece a esta ventana"
            ));
        }
        sessions.remove(session_id)
    };
    if let Some(sesion) = sesion {
        cerrar_sesion_de(&sesion).await;
    }
    Ok(())
}

/// Cierra las sesiones de una ventana cuando esa ventana se destruye, sin tocar
/// las de las otras: el backend es compartido y sigue vivo. El botón de cerrar
/// del sistema no pasa por el store del frontend, así que el cierre por label
/// vive acá. En segundo plano: el evento de ventana no es `async`.
pub fn close_sessions_for_window(app: &AppHandle, label: String) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();

        // Saca del mapa, bajo un solo lock, exactamente las sesiones de esta
        // ventana, y cierra esas mismas instancias. Al no volver a buscar por id
        // tras soltar el lock, una invocación que reusara un id entre el filtro y
        // el cierre no haría que cerráramos la sesión de otra ventana.
        let suyas: Vec<Arc<TerminalSession>> = {
            let mut sessions = state.sessions.lock().await;
            let ids: Vec<String> = sessions
                .iter()
                .filter(|(_, sesion)| {
                    let duena = sesion
                        .window_label
                        .lock()
                        .unwrap_or_else(|envenenado| envenenado.into_inner());
                    es_duena(&duena, &label)
                })
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| sessions.remove(id)).collect()
        };

        for sesion in &suyas {
            cerrar_sesion_de(sesion).await;
        }

        // La intención de la ventana ya no hace falta: se va con ella.
        state
            .launch
            .lock()
            .unwrap_or_else(|envenenado| envenenado.into_inner())
            .remove(&label);
    });
}

#[tauri::command]
pub async fn async_get_shell_status(
    webview: tauri::WebviewWindow,
    session_id: &str,
    state: State<'_, AppState>,
) -> Result<ShellStatus, String> {
    let session = get_owned_session(&state, session_id, webview.label()).await?;
    let shell_pid = *session.shell_pid.lock().await;

    let Some(shell_pid) = shell_pid else {
        return Ok(default_shell_status());
    };

    if !is_process_alive(shell_pid) {
        return Err("Shell process has exited".to_string());
    }

    #[cfg(target_os = "linux")]
    {
        Ok(read_shell_status_linux(shell_pid))
    }

    #[cfg(not(target_os = "linux"))]
    {
        Ok(default_shell_status())
    }
}

#[tauri::command]
pub async fn async_take_startup_command(
    webview: tauri::WebviewWindow,
    session_id: &str,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let label = webview.label().to_string();
    let mut mapa = state.launch.lock().unwrap_or_else(|e| e.into_inner());

    let Some(intent) = mapa.get_mut(&label) else {
        return Ok(None);
    };
    let Some(command) = intent.startup_command.clone() else {
        return Ok(None);
    };

    match intent.startup_claim.as_deref() {
        None => {
            intent.startup_claim = Some(session_id.to_string());
            Ok(Some(command))
        }
        Some(claimed_by) if claimed_by == session_id => Ok(Some(command)),
        Some(_) => Ok(None),
    }
}

#[tauri::command]
pub async fn async_confirm_startup_command_delivered(
    webview: tauri::WebviewWindow,
    session_id: &str,
    delivered_command: &str,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let label = webview.label().to_string();
    let mut mapa = state.launch.lock().unwrap_or_else(|e| e.into_inner());

    let Some(intent) = mapa.get_mut(&label) else {
        return Ok(());
    };

    let claim_matches = intent
        .startup_claim
        .as_ref()
        .is_some_and(|claimed_by| claimed_by == session_id);
    let command_matches = intent
        .startup_command
        .as_ref()
        .is_some_and(|value| value == delivered_command);

    if claim_matches && command_matches {
        intent.startup_command.take();
        intent.startup_claim.take();
    }

    Ok(())
}

use std::cell::RefCell;

use gtk::prelude::WidgetExt;

thread_local! {
    pub static OVERLAY_WIN: RefCell<Option<gtk::Window>> = const { RefCell::new(None) };
}

#[tauri::command]
pub fn is_overlay_mode(webview: tauri::WebviewWindow, state: tauri::State<'_, AppState>) -> bool {
    // Sólo la ventana inicial `main` del proceso overlay es el desplegable. Las
    // ventanas que crea una segunda invocación (`term-<n>`) son siempre normales,
    // aunque las hospede el proceso del overlay.
    state.is_overlay && webview.label() == "main"
}

#[tauri::command]
pub fn show_overlay(webview: tauri::WebviewWindow) -> Result<(), String> {
    exigir_ventana_overlay(&webview)?;
    mostrar_overlay()
}

#[tauri::command]
pub fn hide_overlay(webview: tauri::WebviewWindow) -> Result<(), String> {
    exigir_ventana_overlay(&webview)?;
    ocultar_overlay()
}

/// Sólo la ventana `main` del proceso overlay controla el desplegable; una
/// `term-*` normal hospedada por ese mismo proceso no lo togglea. Los comandos
/// `show_overlay`/`hide_overlay` resuelven sobre el único overlay del proceso
/// (el `thread_local` `OVERLAY_WIN`), así que sin este filtro cualquier webview
/// podría mostrarlo u ocultarlo.
fn exigir_ventana_overlay(webview: &tauri::WebviewWindow) -> Result<(), String> {
    if webview.label() != "main" {
        return Err("Sólo la ventana principal controla el overlay".to_string());
    }
    Ok(())
}

pub fn mostrar_overlay() -> Result<(), String> {
    OVERLAY_WIN.with(|win| {
        win.borrow()
            .as_ref()
            .ok_or_else(|| "Overlay window not initialized".to_string())
            .map(|w| w.show_all())
    })
}

pub fn ocultar_overlay() -> Result<(), String> {
    OVERLAY_WIN.with(|win| {
        win.borrow()
            .as_ref()
            .ok_or_else(|| "Overlay window not initialized".to_string())
            .map(|w| w.hide())
    })
}

/// Portapapeles del sistema.
///
/// El webview no puede leer el portapapeles: WebKitGTK no implementa el permiso
/// «clipboard-read», así que `navigator.clipboard.readText()` no sirve y sin
/// leerlo no hay «Pegar» en el menú. GTK sí puede, porque es el que ya tiene la
/// conexión con el compositor, pero sus funciones de portapapeles sólo se pueden
/// llamar desde el hilo principal: de ahí el salto y el canal para traer la
/// respuesta.
fn with_clipboard<T, F>(app: &AppHandle, action: F) -> Result<T, String>
where
    F: FnOnce(&gtk::Clipboard) -> T + Send + 'static,
    T: Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::channel();

    app.run_on_main_thread(move || {
        let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
        let _ = sender.send(action(&clipboard));
    })
    .map_err(|error| error.to_string())?;

    receiver.recv().map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn clipboard_read_text(app: AppHandle) -> Result<String, String> {
    with_clipboard(&app, |clipboard| {
        clipboard
            .wait_for_text()
            .map(|text| text.to_string())
            .unwrap_or_default()
    })
}

#[tauri::command]
pub async fn clipboard_write_text(app: AppHandle, text: String) -> Result<(), String> {
    with_clipboard(&app, move |clipboard| {
        clipboard.set_text(&text);
        // Pedirle al gestor de portapapeles que se quede con el texto: sin
        // esto, lo copiado se pierde al cerrar la ventana del terminal.
        clipboard.store();
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Una línea de `/proc/PID/stat` real, de una zsh.
    const STAT_ZSH: &str =
        "1234 (zsh) S 1200 1234 1234 34816 1300 4194304 900 0 0 0 1 2 0 0 20 0 1 0 999 0 0";

    #[test]
    fn se_leen_el_grupo_y_el_primer_plano() {
        // Campos tras el `)`: estado, ppid, pgrp, sid, tty, tpgid -> pgrp=1234,
        // tpgid=1300.
        let (pgrp, tpgid) = parse_stat_pgrp_tpgid(STAT_ZSH).unwrap();
        assert_eq!(pgrp, 1234);
        assert_eq!(tpgid, 1300);
    }

    #[test]
    fn un_nombre_de_proceso_con_espacios_no_corre_los_campos() {
        // El nombre está entre paréntesis y puede tener espacios. Partir por
        // espacios desde el principio daría los campos corridos y un comando en
        // primer plano inventado.
        let stat = "77 (Web Content) S 70 77 77 0 -1 4194304 1 0 0 0 1 2 0 0 20 0 1 0 5 0 0";
        let (pgrp, tpgid) = parse_stat_pgrp_tpgid(stat).unwrap();
        assert_eq!(pgrp, 77);
        assert_eq!(tpgid, -1);
    }

    #[test]
    fn un_nombre_con_parentesis_se_lee_por_el_ultimo() {
        // Un ejecutable puede llamarse así, y es la razón por la que se busca el
        // último `)` y no el primero.
        let stat = "88 (raro) cosa) S 80 88 88 0 91 4194304 1 0 0 0 1 2 0 0 20 0 1 0 5 0 0";
        let (pgrp, tpgid) = parse_stat_pgrp_tpgid(stat).unwrap();
        assert_eq!(pgrp, 88);
        assert_eq!(tpgid, 91);
    }

    #[test]
    fn una_linea_truncada_no_inventa_valores() {
        assert!(parse_stat_pgrp_tpgid("1 (init) S 0 1").is_none());
        assert!(parse_stat_pgrp_tpgid("basura sin parentesis").is_none());
        assert!(parse_stat_pgrp_tpgid("").is_none());
    }

    #[test]
    fn los_argumentos_se_juntan_con_espacios() {
        // /proc/PID/cmdline separa con bytes nulos y suele terminar en uno.
        let data = b"git\0commit\0-m\0mensaje\0";
        assert_eq!(parse_cmdline(data).unwrap(), "git commit -m mensaje");
    }

    #[test]
    fn un_cmdline_vacio_no_da_comando() {
        // Los procesos de kernel tienen el cmdline vacío.
        assert!(parse_cmdline(b"").is_none());
        assert!(parse_cmdline(b"\0\0\0").is_none());
    }

    #[test]
    fn un_comando_largo_con_acentos_no_paniquea() {
        // Este es el caso que rompía: el recorte era por bytes con
        // `&joined[..117]`, así que 116 caracteres seguidos de una `ñ` dejaban
        // el corte en medio del carácter y el hilo se caía. Una ruta con acento
        // alcanza para llegar acá.
        let mut comando = "a".repeat(116);
        comando.push('ñ');
        comando.push_str(&"b".repeat(200));

        let resultado = parse_cmdline(comando.as_bytes()).expect("tiene que devolver algo");
        assert!(resultado.ends_with("..."));
        assert!(resultado.chars().count() <= CMDLINE_MAX);
    }

    #[test]
    fn el_recorte_cuenta_caracteres_y_no_bytes() {
        // Con 200 caracteres multibyte el largo en bytes es el triple; recortar
        // por bytes habría dejado bastante menos texto del que cabe.
        let comando = "ñ".repeat(200);
        let resultado = parse_cmdline(comando.as_bytes()).unwrap();
        assert_eq!(resultado.chars().count(), CMDLINE_MAX);
        assert!(resultado.starts_with('ñ'));
    }

    #[test]
    fn un_comando_corto_pasa_entero() {
        assert_eq!(parse_cmdline(b"ls\0-la\0").unwrap(), "ls -la");
        // Justo en el límite tampoco se toca.
        let justo = "a".repeat(CMDLINE_MAX);
        assert_eq!(parse_cmdline(justo.as_bytes()).unwrap(), justo);
    }
}

#[cfg(test)]
mod tests_shells {
    use super::*;

    const DE_SIEMPRE: [&str; 4] = ["/bin/bash", "/bin/sh", "bash", "sh"];

    fn aplanar(candidatos: &[Vec<String>]) -> Vec<&str> {
        candidatos.iter().map(|c| c[0].as_str()).collect()
    }

    #[test]
    fn con_shell_propia_va_primera_y_siguen_las_de_siempre() {
        let candidatos = shell_candidates_de(Some("/usr/bin/fish".to_string()));
        let nombres = aplanar(&candidatos);
        assert_eq!(nombres[0], "/usr/bin/fish");
        assert_eq!(&nombres[1..], DE_SIEMPRE);
    }

    #[test]
    fn sin_shell_en_el_entorno_quedan_solo_las_de_siempre_en_orden() {
        let candidatos = shell_candidates_de(None);
        assert_eq!(aplanar(&candidatos), DE_SIEMPRE);
    }

    #[test]
    fn una_shell_vacia_o_de_espacios_se_ignora() {
        for valor in ["", "   ", "\t \n"] {
            let candidatos = shell_candidates_de(Some(valor.to_string()));
            assert_eq!(aplanar(&candidatos), DE_SIEMPRE, "valor: {valor:?}");
        }
    }

    #[test]
    fn la_shell_propia_se_recorta_de_espacios() {
        let candidatos = shell_candidates_de(Some("  /usr/bin/zsh \n".to_string()));
        assert_eq!(aplanar(&candidatos)[0], "/usr/bin/zsh");
    }

    #[test]
    fn una_shell_que_coincide_con_una_de_siempre_no_se_repite() {
        for repetida in DE_SIEMPRE {
            let candidatos = shell_candidates_de(Some(repetida.to_string()));
            let nombres = aplanar(&candidatos);
            assert_eq!(nombres.len(), DE_SIEMPRE.len(), "repetida: {repetida}");
            assert_eq!(nombres[0], repetida);
            assert_eq!(nombres.iter().filter(|n| **n == repetida).count(), 1);
            for esperada in DE_SIEMPRE {
                assert!(nombres.contains(&esperada), "falta {esperada}");
            }
        }
    }

    #[test]
    fn cada_candidato_es_un_argv_de_un_solo_elemento() {
        let candidatos = shell_candidates_de(Some("/usr/bin/fish".to_string()));
        assert!(candidatos.iter().all(|c| c.len() == 1));
    }

    #[test]
    fn el_envoltorio_toma_la_shell_del_entorno_y_deja_las_de_siempre() {
        // No se toca el entorno del proceso: sólo se comprueba la forma.
        let candidatos = shell_candidates();
        let nombres = aplanar(&candidatos);
        for esperada in DE_SIEMPRE {
            assert!(nombres.contains(&esperada), "falta {esperada}");
        }
        assert!(candidatos.iter().all(|c| c.len() == 1));
    }
}

#[cfg(test)]
mod tests_resolver_programa {
    use super::*;
    use std::ffi::OsString;
    use std::path::Path;

    const CWD: &str = "/home/u/proj";

    fn resolver(arg0: &str, cwd: Option<&str>) -> OsString {
        resolver_programa(arg0, cwd.map(Path::new))
    }

    #[test]
    fn un_relativo_con_barra_sin_prefijo_se_cuelga_del_cwd() {
        assert_eq!(
            resolver("subdir/tool", Some(CWD)),
            OsString::from("/home/u/proj/subdir/tool")
        );
    }

    #[test]
    fn un_relativo_con_punto_barra_se_cuelga_del_cwd_y_queda_absoluto() {
        let resuelto = resolver("./guion", Some(CWD));
        assert!(Path::new(&resuelto).is_absolute());
        assert!(Path::new(&resuelto).starts_with(CWD));
        assert!(Path::new(&resuelto).ends_with("guion"));
    }

    #[test]
    fn un_relativo_con_punto_punto_se_cuelga_del_cwd() {
        let resuelto = resolver("../x/y", Some(CWD));
        assert!(Path::new(&resuelto).is_absolute());
        assert!(Path::new(&resuelto).starts_with(CWD));
        assert!(Path::new(&resuelto).ends_with("x/y"));
    }

    #[test]
    fn un_absoluto_queda_igual_aunque_haya_cwd() {
        assert_eq!(
            resolver("/bin/bash", Some(CWD)),
            OsString::from("/bin/bash")
        );
    }

    #[test]
    fn un_nombre_pelado_queda_igual_y_se_busca_por_path() {
        assert_eq!(resolver("htop", Some(CWD)), OsString::from("htop"));
    }

    #[test]
    fn sin_cwd_ningun_programa_cambia() {
        for arg0 in ["subdir/tool", "./guion", "../x/y", "/bin/bash", "htop"] {
            assert_eq!(resolver(arg0, None), OsString::from(arg0), "arg0: {arg0}");
        }
    }
}

#[cfg(test)]
mod tests_es_duena {
    use super::es_duena;

    #[test]
    fn la_ventana_duena_coincide() {
        assert!(es_duena(&Some("term-2".to_string()), "term-2"));
    }

    #[test]
    fn otra_ventana_no_es_la_duena() {
        assert!(!es_duena(&Some("term-2".to_string()), "main"));
    }

    #[test]
    fn una_sesion_sin_duena_no_es_de_nadie() {
        assert!(!es_duena(&None, "main"));
        assert!(!es_duena(&None, ""));
    }
}

#[cfg(test)]
mod tests_ppid_de_stat {
    use super::ppid_de_stat;

    #[test]
    fn una_linea_normal_devuelve_el_ppid() {
        let linea = "12345 (bash) S 100 12345 12345 34816 12345 4194304 1 2 3 4";
        assert_eq!(ppid_de_stat(linea), Some(100));
    }

    #[test]
    fn un_comm_con_espacios_y_parentesis_no_corre_los_campos() {
        let linea = "42 (my (weird) proc) S 7 42 42 0 -1 4194304";
        assert_eq!(ppid_de_stat(linea), Some(7));
    }

    #[test]
    fn un_comm_que_imita_otro_stat_no_engana() {
        let linea = "42 (x) S 999 1 1 (y) S 5 0) R 7 42";
        // El último `)` manda: después queda `R 7 ...`.
        assert_eq!(ppid_de_stat(linea), Some(7));
    }

    #[test]
    fn la_entrada_vacia_no_tiene_ppid() {
        assert_eq!(ppid_de_stat(""), None);
    }

    #[test]
    fn una_linea_sin_parentesis_no_tiene_ppid() {
        assert_eq!(ppid_de_stat("12345 bash S 100"), None);
    }

    #[test]
    fn una_linea_sin_campos_suficientes_no_tiene_ppid() {
        assert_eq!(ppid_de_stat("1 (bash)"), None);
        assert_eq!(ppid_de_stat("1 (bash) S"), None);
    }

    #[test]
    fn un_ppid_que_no_es_numero_no_tiene_ppid() {
        assert_eq!(ppid_de_stat("1 (bash) S abc 1"), None);
    }
}

#[cfg(test)]
mod tests_starttime {
    use super::{es_nuestra_shell, starttime_de_proceso, starttime_de_stat};
    use std::process::{Child, Command, Stdio};

    /// Un `/proc/<pid>/stat` sintético: el valor del campo N (desde el 4) es
    /// `N * 10`, así el `starttime` —campo 22— tiene que dar exactamente 220 y
    /// cualquier `nth` corrido devuelve otro número.
    fn stat_sintetico(comm: &str) -> String {
        let campos: Vec<String> = (3..=52)
            .map(|n| {
                if n == 3 {
                    "S".to_string()
                } else {
                    (n * 10).to_string()
                }
            })
            .collect();
        format!("4242 ({comm}) {}", campos.join(" "))
    }

    /// Un hijo nuestro, vivo hasta que el llamador lo mate.
    fn hijo_dormido() -> Child {
        Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .spawn()
            .expect("sleep debería existir")
    }

    fn matar(mut hijo: Child) {
        let _ = hijo.kill();
        let _ = hijo.wait();
    }

    #[test]
    fn el_starttime_es_el_campo_22_del_stat() {
        assert_eq!(starttime_de_stat(&stat_sintetico("bash")), Some(220));
    }

    #[test]
    fn un_comm_con_espacios_y_parentesis_no_corre_el_starttime() {
        assert_eq!(
            starttime_de_stat(&stat_sintetico("my (weird) 1 2 3) proc")),
            Some(220)
        );
    }

    #[test]
    fn una_linea_con_menos_de_22_campos_no_tiene_starttime() {
        // 19 valores tras el `)`: falta justo el campo 22.
        let corta = "1 (bash) S 100 1 1 0 -1 4194304 1 2 3 4 5 6 7 8 9 10 11 12";
        assert_eq!(starttime_de_stat(corta), None);
        assert_eq!(starttime_de_stat(""), None);
        assert_eq!(starttime_de_stat("1 (bash)"), None);
        assert_eq!(starttime_de_stat("sin parentesis 1 2 3"), None);
    }

    #[test]
    fn un_starttime_que_no_es_numero_no_se_acepta() {
        let linea = format!("1 (x) {}", vec!["S"; 20].join(" "));
        assert_eq!(starttime_de_stat(&linea), None);
    }

    #[test]
    fn el_starttime_del_propio_proceso_coincide_con_leer_proc_a_mano() {
        let a_mano = std::fs::read_to_string("/proc/self/stat").unwrap();
        let esperado = starttime_de_stat(&a_mano);
        assert!(esperado.is_some());
        assert_eq!(starttime_de_proceso(std::process::id()), esperado);
    }

    #[test]
    fn un_pid_inexistente_no_tiene_starttime_ni_es_nuestra_shell() {
        assert_eq!(starttime_de_proceso(u32::MAX), None);
        assert!(!es_nuestra_shell(u32::MAX, None));
        assert!(!es_nuestra_shell(u32::MAX, Some(1)));
    }

    #[test]
    fn un_hijo_nuestro_con_su_starttime_es_nuestra_shell() {
        let hijo = hijo_dormido();
        let st = starttime_de_proceso(hijo.id());
        assert!(st.is_some());
        assert!(es_nuestra_shell(hijo.id(), st));
        matar(hijo);
    }

    #[test]
    fn un_hijo_nuestro_con_otro_starttime_no_es_nuestra_shell() {
        // Mismo pid, mismo PPID, otra encarnación: el pid reusado. Con el chequeo
        // viejo (sólo PPID) esto daba `true` y se le mandaba SIGHUP.
        let hijo = hijo_dormido();
        let st = starttime_de_proceso(hijo.id()).unwrap();
        assert!(!es_nuestra_shell(hijo.id(), Some(st + 1)));
        assert!(!es_nuestra_shell(hijo.id(), Some(0)));
        matar(hijo);
    }

    #[test]
    fn sin_starttime_capturado_cae_al_chequeo_de_ppid() {
        let hijo = hijo_dormido();
        assert!(es_nuestra_shell(hijo.id(), None));
        matar(hijo);
    }

    #[test]
    fn un_proceso_que_no_es_hijo_nuestro_se_rechaza_aunque_el_starttime_coincida() {
        let pid = std::process::id();
        let st = starttime_de_proceso(pid);
        assert!(!es_nuestra_shell(pid, st));
    }

    #[test]
    fn un_hijo_cosechado_deja_de_ser_nuestra_shell() {
        let hijo = hijo_dormido();
        let pid = hijo.id();
        let st = starttime_de_proceso(pid);
        matar(hijo);
        assert!(!es_nuestra_shell(pid, st));
    }
}

#[cfg(test)]
mod tests_shell_de_entorno {
    use super::shell_de_entorno;

    fn par(clave: &str, valor: &str) -> (String, String) {
        (clave.to_string(), valor.to_string())
    }

    #[test]
    fn devuelve_la_shell_del_entorno_forwardeado() {
        let entorno = vec![par("PATH", "/usr/bin"), par("SHELL", "/usr/bin/fish")];

        assert_eq!(
            shell_de_entorno(&entorno),
            Some("/usr/bin/fish".to_string())
        );
    }

    #[test]
    fn sin_shell_en_el_entorno_no_hay_valor() {
        assert_eq!(shell_de_entorno(&[par("PATH", "/usr/bin")]), None);
        assert_eq!(shell_de_entorno(&[]), None);
    }
}

#[cfg(test)]
mod tests_aplicar_entorno {
    use super::aplicar_entorno;
    use portable_pty::CommandBuilder;

    fn par(clave: &str, valor: &str) -> (String, String) {
        (clave.to_string(), valor.to_string())
    }

    #[test]
    fn pone_cada_par_del_entorno_forwardeado() {
        let mut cmd = CommandBuilder::new("sh");

        aplicar_entorno(&mut cmd, &[par("FOO", "bar"), par("PATH", "/x")]);

        assert_eq!(cmd.get_env("FOO").and_then(|v| v.to_str()), Some("bar"));
        assert_eq!(cmd.get_env("PATH").and_then(|v| v.to_str()), Some("/x"));
    }

    #[test]
    fn limpia_el_entorno_previo_antes_de_poner_el_forwardeado() {
        let mut cmd = CommandBuilder::new("sh");
        cmd.env("VIEJO", "1");

        aplicar_entorno(&mut cmd, &[par("NUEVO", "2")]);

        assert!(cmd.get_env("VIEJO").is_none());
        assert_eq!(cmd.get_env("NUEVO").and_then(|v| v.to_str()), Some("2"));
    }
}

#[cfg(test)]
mod tests_teardown {
    use super::{abrir_pidfd, escalar_teardown, pidfd_vivo};
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    const GRACIA_CORTA: Duration = Duration::from_millis(300);
    const SONDEO_CORTO: Duration = Duration::from_millis(20);

    /// ¿Este kernel/entorno permite `pidfd_open`? Si no (kernel < 5.3, seccomp),
    /// producción cae al fallback a propósito y las pruebas de pidfd se saltan.
    fn pidfd_soportado() -> bool {
        // SAFETY: `pidfd_open` sobre el propio pid no toca memoria; devuelve un fd
        // nuevo (que se cierra enseguida) o < 0.
        let r = unsafe {
            libc::syscall(
                libc::SYS_pidfd_open,
                std::process::id() as libc::pid_t,
                0 as libc::c_uint,
            )
        };
        if r >= 0 {
            // SAFETY: `r` es un descriptor recién abierto que poseemos.
            unsafe {
                libc::close(r as libc::c_int);
            }
            return true;
        }
        // Sólo ENOSYS cuenta como «sin soporte» (se salta). Cualquier otro error
        // (EMFILE, etc.) devuelve true: la prueba corre y `abrir_pidfd` falla
        // adentro, haciendo visible el error inesperado.
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOSYS)
    }

    fn cosechar(mut hijo: Child) {
        let _ = hijo.kill();
        let _ = hijo.wait();
    }

    fn hijo_dormido() -> Child {
        Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .spawn()
            .expect("sleep debería existir")
    }

    /// Un hijo que ignora SIGHUP. Espera a que avise por stdout que ya instaló el
    /// `trap`: si el SIGHUP llegara antes, el `sh` moriría por la señal y la prueba
    /// no ejercitaría la escalada. El `exec` conserva la señal ignorada y evita un
    /// nieto huérfano.
    fn hijo_que_ignora_sighup() -> Child {
        let mut hijo = Command::new("sh")
            .args(["-c", "trap \"\" HUP; echo listo; exec sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("sh debería existir");
        let mut linea = String::new();
        let leido =
            BufReader::new(hijo.stdout.as_mut().expect("stdout con pipe")).read_line(&mut linea);
        if leido.is_err() || linea.trim() != "listo" {
            let _ = hijo.kill();
            let _ = hijo.wait();
            panic!("el hijo debería avisar que está listo (leído: {linea:?})");
        }
        hijo
    }

    #[test]
    fn abrir_pidfd_de_un_hijo_vivo_da_un_descriptor() {
        if !pidfd_soportado() {
            return;
        }
        let hijo = hijo_dormido();
        let fd = abrir_pidfd(hijo.id());
        cosechar(hijo);
        assert!(fd.is_some());
    }

    #[test]
    fn abrir_pidfd_de_un_pid_inexistente_da_none() {
        assert!(abrir_pidfd(u32::MAX).is_none());
    }

    #[test]
    fn un_pidfd_reporta_vivo_al_hijo_y_deja_de_hacerlo_al_cosecharlo() {
        if !pidfd_soportado() {
            return;
        }
        let mut hijo = hijo_dormido();
        let fd = abrir_pidfd(hijo.id());
        let vivo_antes = fd.as_ref().map(pidfd_vivo);

        hijo.kill().expect("matar al hijo");
        hijo.wait().expect("cosechar al hijo");
        let vivo_despues = fd.as_ref().map(pidfd_vivo);

        // Se afirma recién con el hijo ya cosechado: un fallo no deja un zombi.
        assert_eq!(vivo_antes, Some(true), "el hijo vivo debe verse vivo");
        assert_eq!(
            vivo_despues,
            Some(false),
            "un pidfd de un proceso cosechado nunca debe reportar vivo, \
             aunque el número de pid se reusara"
        );
    }

    #[test]
    fn la_escalada_mata_con_sigkill_al_job_que_ignora_sighup() {
        if !pidfd_soportado() {
            return;
        }
        let mut hijo = hijo_que_ignora_sighup();
        let Some(fd) = abrir_pidfd(hijo.id()) else {
            cosechar(hijo);
            panic!("pidfd del hijo vivo");
        };

        let hizo_falta_sigkill = escalar_teardown(fd, GRACIA_CORTA, SONDEO_CORTO);

        // El SIGKILL se entrega de forma asíncrona: se sondea acotado en vez de
        // `wait()`, que colgaría 60 s si la escalada no hubiese matado al hijo.
        let mut estado = None;
        for _ in 0..250 {
            estado = hijo.try_wait().expect("consultar al hijo");
            if estado.is_some() {
                break;
            }
            std::thread::sleep(SONDEO_CORTO);
        }
        if estado.is_none() {
            let _ = hijo.kill();
            let _ = hijo.wait();
        }
        assert!(
            hizo_falta_sigkill,
            "el hijo ignora SIGHUP: la escalada debía llegar al SIGKILL"
        );
        assert_eq!(
            estado.and_then(|e| e.signal()),
            Some(libc::SIGKILL),
            "el hijo debe haber muerto por SIGKILL, no seguir vivo ni salir solo"
        );
    }

    #[test]
    fn la_escalada_no_necesita_sigkill_si_el_hijo_muere_con_sighup() {
        if !pidfd_soportado() {
            return;
        }
        let mut hijo = hijo_dormido();
        let Some(fd) = abrir_pidfd(hijo.id()) else {
            cosechar(hijo);
            panic!("pidfd del hijo vivo");
        };

        // Se cosecha en paralelo: un zombi sin cosechar seguiría contando como vivo
        // para el pidfd y la escalada llegaría al SIGKILL sin necesidad.
        let cosecha = std::thread::spawn(move || hijo.wait().expect("cosechar al hijo"));
        let hizo_falta_sigkill = escalar_teardown(fd, Duration::from_secs(10), SONDEO_CORTO);
        let estado = cosecha.join().expect("hilo de cosecha");

        assert!(!hizo_falta_sigkill, "el SIGHUP basta para este hijo");
        assert_eq!(estado.signal(), Some(libc::SIGHUP));
    }
}
