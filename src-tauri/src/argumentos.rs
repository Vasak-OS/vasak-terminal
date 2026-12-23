//! Qué pidió la línea de comandos.
//!
//! `vasak-terminal` sólo se abría a mano. Ningún programa podía pedirle que
//! corriera algo, que es lo que hace cualquier otra terminal con `-e`, y eso la
//! dejaba afuera de todo lo que necesita abrir una consola: los instaladores,
//! los `.desktop` con `Terminal=true`, los editores. El caso que lo destapó fue
//! `limine-snapper-restore`, que prueba quince terminales por nombre —konsole,
//! kgx, gnome-terminal, foot, kitty, alacritty…— y termina en un
//! «No suitable terminal found», porque ninguna de las quince es ésta y la
//! nuestra no entendía el `-e` con el que las llama a todas.
//!
//! # Lo que se acepta
//!
//! `-e`, `--command` y `--` marcan dónde empieza el programa; las tres porque
//! las tres se usan —xterm y konsole llaman con `-e`, gnome-terminal con `--`—
//! y quien escribe el llamador no siempre puede elegir.
//!
//! Después de la marca va el programa con sus argumentos, uno por token. La
//! forma de un solo token con espacios —`-e "ls -la"`— también se entiende,
//! porque es como la escribe la gente a mano.
//!
//! Esa segunda forma es ambigua y hay que desempatarla mirando el disco:
//! `-e "/tmp/mi programa"` es **un** programa cuyo nombre lleva un espacio, y
//! `-e "ls -la"` son dos cosas. Partir siempre rompe el primero; no partir nunca
//! rompe el segundo. Así que primero se prueba el token entero como programa, y
//! sólo si no existe se parte con las reglas de la shell.
//!
//! # Lo que no
//!
//! Nada después de la marca se interpreta como opción nuestra. `-e algo
//! --overlay` corre `algo --overlay`, y no abre la ventana desplegable: el
//! `--overlay` es del programa, no de la terminal. Antes esto se miraba con un
//! `args().any(|a| a == "--overlay")` sobre la línea entera, que habría hecho
//! exactamente lo contrario.

use shell_words::split;
use std::path::{Path, PathBuf};

/// Lo que la línea de comandos pidió.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Invocacion {
    /// La ventana desplegable.
    pub overlay: bool,
    /// El programa a correr, ya separado en argumentos. `None` es la shell de
    /// siempre.
    pub comando: Option<Vec<String>>,
}

/// Dónde empieza el programa.
const MARCAS: [&str; 3] = ["-e", "--command", "--"];

/// Lee la línea de comandos, sin el nombre del programa.
pub fn leer(args: &[String]) -> Invocacion {
    let rutas = rutas_del_entorno();

    leer_con(args, |programa| esta_disponible(programa, &rutas))
}

/// Lo mismo, resolviendo un `-e` relativo contra `base` —el `cwd` de quien
/// invocó— y no contra el del proceso. Para las ventanas que abre una segunda
/// invocación, que llega con su propio directorio.
pub fn leer_en(args: &[String], base: &Path) -> Invocacion {
    let rutas = rutas_del_entorno();

    leer_con(args, |programa| esta_disponible_en(programa, &rutas, base))
}

/// Lo mismo que `leer_en`, pero con el PATH ya partido por parámetro —el de quien
/// invocó, forwardeado desde su entorno— en vez del del proceso residente. Así la
/// desambiguación de un `-e "x y"` mira el PATH del lanzador, igual que el spawn.
pub fn leer_en_con_rutas(args: &[String], base: &Path, rutas: &[PathBuf]) -> Invocacion {
    leer_con(args, |programa| esta_disponible_en(programa, rutas, base))
}

/// Lo mismo, diciéndole cómo se comprueba que un programa exista.
///
/// Por parámetro para poder probarlo: con el disco de verdad, la prueba diría
/// cosas distintas según qué tenga instalado quien la corra.
pub fn leer_con(args: &[String], existe: impl Fn(&str) -> bool) -> Invocacion {
    let mut overlay = false;

    for (posicion, arg) in args.iter().enumerate() {
        if MARCAS.contains(&arg.as_str()) {
            return Invocacion {
                // Un `--overlay` de más atrás no se pierde acá: la desplegable
                // es una ventana única y compartida, y meterle un programa
                // ajeno sería colgárselo a la sesión de otro. Con un comando,
                // la ventana es común y propia.
                overlay: false,
                comando: comando_de(&args[posicion + 1..], &existe),
            };
        }

        if arg == "--overlay" {
            overlay = true;
        }
    }

    Invocacion {
        overlay,
        comando: None,
    }
}

/// El programa que sigue a la marca.
fn comando_de(resto: &[String], existe: impl Fn(&str) -> bool) -> Option<Vec<String>> {
    let argv = match resto {
        // `-e` y nada más. No hay programa, así que se abre la shell de
        // siempre: mejor una terminal común que una ventana que se cierra sola.
        [] => return None,
        // Un solo token con espacios: o es un programa con un espacio en el
        // nombre, o es una línea escrita a mano. Gana el programa si existe.
        [solo] if solo.contains(char::is_whitespace) && !existe(solo) => split(solo).ok()?,
        _ => resto.to_vec(),
    };

    // Un programa vacío no se puede ejecutar, y `CommandBuilder` con la cadena
    // vacía falla más tarde y más lejos.
    if argv.first().is_none_or(|programa| programa.is_empty()) {
        return None;
    }

    Some(argv)
}

/// Si el programa existe y se puede ejecutar.
///
/// Se comprueba **antes** de abrir la ventana, y no se deja para el momento de
/// arrancar el PTY. Un `-e` con un programa que no está deja, si no, una ventana
/// abierta y vacía para siempre: el error aparece en la consola del webview, que
/// nadie mira, y quien la abrió —un instalador, un `.desktop`, un guion— se
/// queda esperando algo que no va a pasar. Medido así antes de esta comprobación.
///
/// `rutas` es el PATH ya partido, por parámetro para poder probarlo: con el del
/// equipo, la prueba diría cosas distintas según qué tenga instalado quien la
/// corra.
pub fn esta_disponible(programa: &str, rutas: &[PathBuf]) -> bool {
    esta_disponible_en(
        programa,
        rutas,
        &std::env::current_dir().unwrap_or_default(),
    )
}

/// Lo mismo, pero resolviendo un camino relativo contra `base` y no contra el
/// `cwd` del proceso. Importa para una segunda invocación: trae su propio `cwd`,
/// y un `-e ./guion` suyo es relativo a ése, no al del backend que ya corría.
pub fn esta_disponible_en(programa: &str, rutas: &[PathBuf], base: &Path) -> bool {
    // Con una barra es un camino, y el PATH no interviene — igual que en la
    // shell. Si es relativo, se cuelga de `base`.
    if programa.contains('/') {
        let ruta = Path::new(programa);
        let resuelta = if ruta.is_absolute() {
            ruta.to_path_buf()
        } else {
            base.join(ruta)
        };
        return es_ejecutable(&resuelta);
    }

    // Una entrada relativa del PATH —o la vacía, que es el directorio actual— se
    // resuelve también contra `base` y no contra el `cwd` del proceso: para la
    // segunda invocación, el directorio que manda es el de quien lanzó, no el del
    // backend residente.
    rutas.iter().any(|ruta| {
        let dir = if ruta.is_absolute() {
            ruta.clone()
        } else {
            base.join(ruta)
        };
        es_ejecutable(&dir.join(programa))
    })
}

#[cfg(unix)]
fn es_ejecutable(ruta: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(ruta)
        .map(|datos| datos.is_file() && datos.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn es_ejecutable(ruta: &Path) -> bool {
    ruta.is_file()
}

/// El PATH del entorno del proceso, partido. Vacío si no hay.
pub fn rutas_del_entorno() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default()
}

/// Parte un valor de `PATH` —el `$PATH` forwardeado de quien invocó— en rutas,
/// igual que `rutas_del_entorno` con el del proceso. Un `PATH` vacío da un
/// componente vacío (el directorio actual), que `esta_disponible_en` resuelve
/// contra la base; no se saltea, para no partir un `-e "x y"` que vive en el `cwd`
/// del lanzador cuando su `PATH` está vacío.
pub fn rutas_de_path(path: &str) -> Vec<PathBuf> {
    std::env::split_paths(path).collect()
}

/// El `PATH` de un entorno forwardeado (pares `KEY=VALUE`), partido en rutas. Si
/// el entorno no trae `PATH`, vacío —como `rutas_del_entorno` cuando el proceso no
/// tiene `PATH`—.
pub fn rutas_de_entorno(entorno: &[(String, String)]) -> Vec<PathBuf> {
    entorno
        .iter()
        .find(|(clave, _)| clave == "PATH")
        .map(|(_, valor)| rutas_de_path(valor))
        .unwrap_or_default()
}

#[cfg(test)]
mod pruebas {
    use super::*;

    /// Ningún programa existe, que es el caso de casi todas las pruebas.
    fn leer_de(args: &[&str]) -> Invocacion {
        leer_de_con(args, |_| false)
    }

    fn leer_de_con(args: &[&str], existe: impl Fn(&str) -> bool) -> Invocacion {
        leer_con(
            &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
            existe,
        )
    }

    fn comando(args: &[&str]) -> Option<Vec<String>> {
        Some(args.iter().map(|a| a.to_string()).collect())
    }

    #[test]
    fn sin_argumentos_es_la_shell_de_siempre() {
        assert_eq!(leer_de(&[]), Invocacion::default());
    }

    #[test]
    fn overlay_sigue_siendo_overlay() {
        assert_eq!(
            leer_de(&["--overlay"]),
            Invocacion {
                overlay: true,
                comando: None
            }
        );
    }

    #[test]
    fn el_programa_va_despues_de_la_marca() {
        // Es la forma con la que llama `limine-snapper-restore`: cada argumento
        // por separado.
        assert_eq!(
            leer_de(&["-e", "sudo", "limine-snapper-sync", "--restore"]).comando,
            comando(&["sudo", "limine-snapper-sync", "--restore"])
        );
    }

    #[test]
    fn las_tres_marcas_valen_lo_mismo() {
        for marca in MARCAS {
            assert_eq!(
                leer_de(&[marca, "htop"]).comando,
                comando(&["htop"]),
                "la marca {marca} no empezó el comando"
            );
        }
    }

    #[test]
    fn un_solo_token_con_espacios_se_parte_como_en_la_shell() {
        assert_eq!(
            leer_de(&["-e", "ls -la '/un directorio'"]).comando,
            comando(&["ls", "-la", "/un directorio"])
        );
    }

    #[test]
    fn un_programa_con_un_espacio_en_el_nombre_no_se_parte() {
        // `-e "/tmp/mi programa"` es un programa, no dos. Partirlo daría
        // «/tmp/mi» y un 127 sobre algo que sí se podía ejecutar.
        let invocacion = leer_de_con(&["-e", "/tmp/mi programa"], |p| p == "/tmp/mi programa");

        assert_eq!(invocacion.comando, comando(&["/tmp/mi programa"]));
    }

    #[test]
    fn un_solo_token_sin_espacios_es_el_programa_entero() {
        assert_eq!(leer_de(&["-e", "htop"]).comando, comando(&["htop"]));
    }

    #[test]
    fn los_argumentos_del_programa_no_son_opciones_nuestras() {
        // Lo importante es el `--overlay`: con la comprobación vieja —un
        // `any()` sobre la línea entera— esto abría la desplegable en vez de
        // correr el programa.
        let invocacion = leer_de(&["-e", "mi-programa", "--overlay"]);

        assert!(!invocacion.overlay);
        assert_eq!(invocacion.comando, comando(&["mi-programa", "--overlay"]));
    }

    #[test]
    fn un_overlay_anterior_no_sobrevive_al_comando() {
        let invocacion = leer_de(&["--overlay", "-e", "htop"]);

        assert!(!invocacion.overlay);
        assert_eq!(invocacion.comando, comando(&["htop"]));
    }

    #[test]
    fn la_marca_sola_no_es_un_comando() {
        assert_eq!(leer_de(&["-e"]).comando, None);
    }

    #[test]
    fn un_programa_vacio_no_es_un_comando() {
        assert_eq!(leer_de(&["-e", ""]).comando, None);
        assert_eq!(leer_de(&["-e", "   "]).comando, None);
    }

    #[test]
    fn una_comilla_sin_cerrar_no_es_un_comando() {
        // `split` falla, y correr media línea sería peor que no correr nada.
        assert_eq!(leer_de(&["-e", "echo 'sin cerrar"]).comando, None);
    }

    /// Un directorio con un ejecutable y un archivo común adentro.
    fn un_directorio_con(ejecutable: &str, comun: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "vasak-terminal-pruebas-{}-{ejecutable}",
            std::process::id()
        ));
        std::fs::create_dir_all(&base).expect("no se pudo crear el directorio");

        std::fs::write(base.join(ejecutable), "#!/bin/sh\n").expect("no se pudo escribir");
        std::fs::set_permissions(
            base.join(ejecutable),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("no se pudo dar permiso");

        std::fs::write(base.join(comun), "no soy ejecutable").expect("no se pudo escribir");
        std::fs::set_permissions(base.join(comun), std::fs::Permissions::from_mode(0o644))
            .expect("no se pudo quitar permiso");

        base
    }

    #[test]
    fn un_programa_del_path_esta_disponible() {
        let dir = un_directorio_con("si-esta", "no-ejecutable");

        assert!(esta_disponible("si-esta", std::slice::from_ref(&dir)));
        assert!(!esta_disponible("no-esta", &[dir]));
    }

    #[test]
    fn un_archivo_sin_permiso_de_ejecucion_no_cuenta() {
        // Si contara, la ventana se abriría igual y el fallo aparecería
        // después, que es justo lo que esta comprobación evita.
        let dir = un_directorio_con("igual", "no-ejecutable");

        assert!(!esta_disponible("no-ejecutable", &[dir]));
    }

    #[test]
    fn un_camino_con_barra_no_mira_el_path() {
        let dir = un_directorio_con("con-barra", "otro");
        let completo = dir.join("con-barra");

        assert!(esta_disponible(completo.to_str().unwrap(), &[]));
        assert!(!esta_disponible("/no/existe/este-programa", &[dir]));
    }

    #[test]
    fn un_directorio_no_es_un_programa() {
        let dir = un_directorio_con("cualquiera", "otro");

        assert!(!esta_disponible(dir.to_str().unwrap(), &[]));
    }

    #[test]
    fn una_ruta_suelta_no_es_un_comando() {
        // Ésa es la otra entrada, la del `%f` del .desktop: un archivo o un
        // directorio que se resuelve aparte. Acá tiene que salir `None` para
        // que ese camino siga existiendo.
        assert_eq!(leer_de(&["/home/alguien/guion.sh"]).comando, None);
    }

    #[test]
    fn un_relativo_con_barra_se_resuelve_contra_la_base_y_no_contra_el_cwd() {
        let base = un_directorio_con("mi-herramienta", "otro");

        assert!(esta_disponible_en("./mi-herramienta", &[], &base));
        assert!(esta_disponible_en("mi-herramienta", &[base.clone()], &base));
    }

    #[test]
    fn un_relativo_no_se_encuentra_con_otra_base() {
        let con_el_programa = un_directorio_con("solo-aca", "otro");
        let sin_el_programa = un_directorio_con("otro-nombre", "otro");

        assert!(esta_disponible_en("./solo-aca", &[], &con_el_programa));
        assert!(!esta_disponible_en("./solo-aca", &[], &sin_el_programa));
    }

    #[test]
    fn un_camino_absoluto_no_depende_de_la_base() {
        let dir = un_directorio_con("absoluto", "otro");
        let otra_base = un_directorio_con("ajeno", "otro");
        let completo = dir.join("absoluto");

        assert!(esta_disponible_en(
            completo.to_str().unwrap(),
            &[],
            &otra_base
        ));
    }

    #[test]
    fn leer_en_desambigua_un_token_con_espacios_usando_la_base() {
        let base = un_directorio_con("x y", "otro");
        let args = vec!["-e".to_string(), "./x y".to_string()];

        // Existe en `base` como un solo ejecutable: no se parte en dos.
        assert_eq!(
            leer_en(&args, &base).comando,
            Some(vec!["./x y".to_string()])
        );

        // Con otra base no existe: se lo trata como una línea escrita a mano.
        let otra = un_directorio_con("nada", "otro");
        assert_eq!(
            leer_en(&args, &otra).comando,
            Some(vec!["./x".to_string(), "y".to_string()])
        );
    }

    #[test]
    fn un_path_con_varias_rutas_se_parte() {
        assert_eq!(
            rutas_de_path("/usr/bin:/opt/x/bin:/home/u/.local/bin"),
            vec![
                PathBuf::from("/usr/bin"),
                PathBuf::from("/opt/x/bin"),
                PathBuf::from("/home/u/.local/bin"),
            ]
        );
    }

    #[test]
    fn un_path_vacio_es_un_componente_vacio() {
        // Como `rutas_del_entorno`: el componente vacío es el directorio actual.
        assert_eq!(rutas_de_path(""), vec![PathBuf::new()]);
    }

    #[test]
    fn un_path_conserva_las_entradas_relativas() {
        assert_eq!(
            rutas_de_path("bin:/usr/bin"),
            vec![PathBuf::from("bin"), PathBuf::from("/usr/bin")]
        );
    }

    fn par(clave: &str, valor: &str) -> (String, String) {
        (clave.to_string(), valor.to_string())
    }

    #[test]
    fn el_path_del_entorno_forwardeado_se_parte_en_rutas() {
        let entorno = vec![par("HOME", "/home/u"), par("PATH", "/usr/bin:/opt/x")];

        assert_eq!(
            rutas_de_entorno(&entorno),
            vec![PathBuf::from("/usr/bin"), PathBuf::from("/opt/x")]
        );
    }

    #[test]
    fn un_entorno_sin_path_no_da_rutas() {
        assert!(rutas_de_entorno(&[par("HOME", "/home/u")]).is_empty());
        assert!(rutas_de_entorno(&[]).is_empty());
    }

    #[test]
    fn una_entrada_relativa_del_path_se_resuelve_contra_la_base() {
        let base = un_directorio_con("x", "y");
        std::fs::create_dir_all(base.join("herr")).unwrap();
        let ejecutable = un_directorio_con("rel-tool", "otro");
        std::fs::rename(ejecutable.join("rel-tool"), base.join("herr/rel-tool")).unwrap();

        let rutas = [PathBuf::from("herr")];
        assert!(esta_disponible_en("rel-tool", &rutas, &base));

        // Con otra base la misma entrada relativa no lo encuentra.
        let otra = un_directorio_con("ajeno-rel", "otro");
        assert!(!esta_disponible_en("rel-tool", &rutas, &otra));
    }

    #[test]
    fn la_entrada_vacia_del_path_es_la_base_y_no_el_cwd() {
        let base = un_directorio_con("en-la-base", "otro");
        let rutas = [PathBuf::new()];

        assert!(esta_disponible_en("en-la-base", &rutas, &base));

        let otra = un_directorio_con("otra-base", "otro");
        assert!(!esta_disponible_en("en-la-base", &rutas, &otra));
    }

    #[test]
    fn leer_en_con_rutas_reconoce_un_programa_del_path() {
        let dir = un_directorio_con("prog con rutas", "otro");
        let base = un_directorio_con("base-rutas", "otro");
        let rutas = [dir];

        let hallado = leer_en_con_rutas(
            &["-e".to_string(), "prog con rutas".to_string()],
            &base,
            &rutas,
        );
        // El nombre lleva espacios: sólo sobrevive entero si se consultan las
        // `rutas` suministradas; si se ignoraran, se partiría en tres tokens.
        assert_eq!(hallado.comando, comando(&["prog con rutas"]));

        // Con un nombre inexistente y con espacios se parte como línea de shell.
        let ausente = leer_en_con_rutas(
            &["-e".to_string(), "no-existe-xyz a".to_string()],
            &base,
            &rutas,
        );
        assert_eq!(ausente.comando, comando(&["no-existe-xyz", "a"]));
    }
}
