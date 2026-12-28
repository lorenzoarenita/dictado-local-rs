# Dictado local (Rust)

Herramienta de dictado por voz para escritorio **Linux** escrita en **Rust**, pensada para funcionar en segundo plano con consumo mínimo y baja latencia. Pulsas un atajo global, hablas y el texto se escribe directamente en la ventana donde estabas trabajando, sin depender de cuentas ni servicios en la nube.

## Arquitectura y detalles técnicos

El proyecto está estructurado como un **workspace de Cargo (Rust edición 2021)** con cuatro crates que separan responsabilidades y aíslan el trabajo pesado de inferencia del servicio de escritorio:

- **`crates/dictado-core`** — captura de audio, configuración, utilidades comunes y lógica central de transcripción.
- **`crates/dictado-worker`** — proceso trabajador dedicado a la inferencia de voz, desacoplado del demonio para evitar bloqueos y aislar el uso de memoria/CPU.
- **`crates/dictado-daemon`** — demonio residente ligero que escucha los atajos globales, coordina el ciclo de grabación/transcripción e inserta el texto en la aplicación activa.
- **`crates/dictado-ui`** — interfaz gráfica y cápsula flotante de estado.
- **`packaging/`** — ficheros de empaquetado e integración con el escritorio Linux.

El perfil `release` compila con optimizaciones agresivas (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`) para reducir tamaño y latencia de arranque.

## Requisitos

- Linux (escritorio X11 / Wayland según entorno).
- **Rust** (edición 2021) y **Cargo**.
- Dependencias de desarrollo de audio y gráficos del sistema (`pkg-config`, librerías ALSA/PipeWire y librerías de ventana).

## Compilación y pruebas

```bash
cargo build --release
cargo test --workspace
```

Los binarios finales se generan en `target/release/`.
