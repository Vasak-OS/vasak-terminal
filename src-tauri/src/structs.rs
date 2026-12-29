use portable_pty::PtyPair;
use std::{
    collections::HashMap,
    io::{Read, Write},
    path::PathBuf,
    sync::{atomic::AtomicU32, Arc, Mutex},
};
use tauri::{async_runtime::Mutex as AsyncMutex, ipc::Channel, ipc::InvokeResponseBody};

pub struct TerminalSession {
    /// `Option` para poder **soltarlo** al cerrar la pestaña.
    ///
    /// Mientras el extremo esclavo siga abierto en este proceso, el maestro no
    /// recibe EOF aunque la shell haya muerto, así que el hilo lector se queda
    /// bloqueado para siempre y con él el par y sus descriptores.
    pub pty_pair: AsyncMutex<Option<PtyPair>>,
    pub writer: AsyncMutex<Box<dyn Write + Send>>,
    // Taken by the push reader thread once the shell starts (see spawn_reader).
    pub reader: AsyncMutex<Option<Box<dyn Read + Send>>>,
    pub shell_started: AsyncMutex<bool>,
    pub shell_pid: AsyncMutex<Option<u32>>,
    /// El `starttime` (campo 22 de `/proc/<pid>/stat`) de la shell, capturado al
    /// arrancarla. Identifica **esta** encarnación del proceso: un pid cosechado
    /// que el núcleo reusa para otro proceso tiene otro `starttime`, así que
    /// comparar el `starttime` antes de señalar evita mandarle SIGHUP a un proceso
    /// ajeno que heredó el número. `None` si no se pudo leer al arrancar.
    pub shell_starttime: AsyncMutex<Option<u64>>,
    /// Un `pidfd` del líder de la shell, capturado al arrancarla. A diferencia del
    /// número de pid, un `pidfd` está atado a **esta** encarnación del proceso:
    /// señalar por él alcanza exactamente a este líder o devuelve `ESRCH` si ya
    /// murió, nunca a un pid que el núcleo haya reusado. Por eso es el camino
    /// primario para el SIGHUP del cierre y para la escalada a SIGKILL, inmune al
    /// TOCTOU entre comprobar la identidad y señalar. `None` si `pidfd_open` falló
    /// (kernel sin el syscall, fds agotadas): ahí el cierre cae al chequeo por
    /// `/proc` (`shell_starttime`) y al SIGHUP al grupo. Se suelta al cosechar la
    /// shell o al cerrar la sesión (el `OwnedFd` cierra el descriptor al dropearse).
    pub shell_pidfd: AsyncMutex<Option<std::os::fd::OwnedFd>>,
    /// Se pone en `false` al cerrar la pestaña, para que el lector corte.
    ///
    /// El hilo lector tiene su propio `Arc<TerminalSession>` y está bloqueado en
    /// `read`, así que sacar la sesión del mapa no lo despertaba: la pestaña se
    /// cerraba y el PTY, el escritor, el canal y la shell seguían vivos hasta
    /// que se cerrara la aplicación.
    pub vivo: std::sync::atomic::AtomicBool,
    /// Por dónde sale lo que escribe el PTY.
    ///
    /// Guardado en la sesión y no capturado por el hilo lector porque un canal
    /// es punto a punto: cuando la vista se vuelve a montar —recarga, HMR—
    /// crea un canal nuevo, y el lector tiene que empezar a escribir en ése. Un
    /// `Mutex` común y no el asíncrono: el lector es un hilo bloqueante y no
    /// puede esperar en un `await`.
    pub output: Mutex<Option<Channel<InvokeResponseBody>>>,
    /// La ventana (su label) dueña de esta sesión. Se registra al crear la shell
    /// para cerrar las sesiones de una ventana cuando esa ventana se destruye,
    /// sin tocar las de las demás —el backend sobrevive a la ventana—.
    pub window_label: Mutex<Option<String>>,
}

/// La intención de lanzamiento de **una** ventana: lo que pidió el `argv` que la
/// abrió. Cada ventana —la inicial `main` y las que crea una segunda invocación
/// reusando el backend— tiene la suya, keyada por el label de la ventana, para
/// que la primera pestaña de esa ventana reciba su programa y su comando de
/// arranque, y no los de otra ventana.
#[derive(Default)]
pub struct LaunchIntent {
    /// El programa que pidió `-e`, si pidió alguno. Se **saca** cuando la primera
    /// shell de la ventana arranca de verdad: quien abra una pestaña nueva en esa
    /// misma ventana recibe su shell y no otra copia del programa.
    pub program: Option<Vec<String>>,
    /// El comando de arranque —entrar a un directorio, correr un guion— que sale
    /// de los argumentos sueltos de la invocación. Lo reclama una sola pestaña.
    pub startup_command: Option<String>,
    /// Qué pestaña reclamó el comando de arranque de esta ventana.
    pub startup_claim: Option<String>,
    /// El `cwd` de quien invocó. `portable-pty` no hereda el directorio, así que
    /// la shell de la ventana arranca acá, y un `-e` relativo se resuelve contra
    /// él y no contra el del proceso que ya estaba corriendo.
    pub cwd: Option<PathBuf>,
    /// El entorno de quien invocó (`KEY=VALUE`), leído de `/proc/<pid>/environ` de
    /// la segunda invocación. `portable-pty` arranca con el entorno del backend
    /// residente, así que sin esto un `-e` corría con el PATH, el SHELL y la
    /// configuración del backend y no con los de quien abrió la ventana. `None`
    /// para la ventana inicial `main`, que ya corre en el entorno de su lanzador.
    pub env: Option<Vec<(String, String)>>,
}

pub struct AppState {
    pub sessions: Arc<AsyncMutex<HashMap<String, Arc<TerminalSession>>>>,
    /// Intención de lanzamiento por ventana (label -> intención). Candado común y
    /// no asíncrono: son miradas y escrituras cortas, sin `await` sostenido, así
    /// el callback de instancia única —que no es `async`— también puede sembrar
    /// la ventana nueva antes de construirla.
    pub launch: Mutex<HashMap<String, LaunchIntent>>,
    pub is_overlay: bool,
    /// Numera las ventanas nuevas para darles un label único (`term-<n>`).
    pub next_window: AtomicU32,
}
