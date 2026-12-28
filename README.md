# Dictado local (Rust)

Herramienta de dictado por voz para Linux escrita en Rust. Se queda corriendo en segundo plano: pulsas un atajo de teclado, hablas y el texto aparece directamente en la ventana donde estabas escribiendo.

## Cómo está organizado

- `crates/dictado-core` — grabación de audio, configuración y transcripción.
- `crates/dictado-worker` — proceso encargado de transcribir el audio.
- `crates/dictado-daemon` — servicio en segundo plano y atajos de teclado.
- `crates/dictado-ui` — interfaz gráfica y cápsula flotante.
- `packaging/` — scripts y ficheros para empaquetarlo en Linux.

## Cómo compilar

Solo necesitas tener Rust y Cargo instalados:

```bash
cargo build --release
```

Los ejecutables quedarán en `target/release/`.
