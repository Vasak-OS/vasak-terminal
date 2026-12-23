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

    let registro = lib
        .find("tauri_plugin_single_instance::init")
        .expect("falta registrar tauri_plugin_single_instance");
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
    assert!(
        lib.contains("abrir_ventana(app, &argv"),
        "el callback de instancia única debe llamar a abrir_ventana"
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
