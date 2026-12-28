# Cobertura de oranpi y respaldo off-site: cerrar la ceguera y sobrevivir a la muerte del M2

Guardian vigila CPU, memoria, disco, temperatura, red y probes de PostgreSQL; deja
afuera systemd, HTTP y Docker. Las métricas no salen del proceso salvo por journal,
Discord y el digest, y no existe silencio ni enfriamiento. Tampoco se revisa la edad
de un backup ya escrito, no hay copia fuera del equipo, y `oranpi` no tiene un timer
que dispare sus backups. Consecuencia: si el M2 del Orange Pi muere se pierde la base
viva y el backup local, y Guardian muere con el equipo sin alcanzar a alertar.

## Specs

**S1.** Colector de systemd y HTTP. El plan dice: "Colector systemd + HTTP y activar
Docker → cubre la ceguera más grande con poco código." Un servicio caído o un endpoint
HTTP que no responde tiene que ser una alerta con la identidad del unit o del endpoint,
no un silencio.

**S2.** Activar Docker. "activar Docker": los dos colectores de Docker existen y están
apagados sólo por `docker.enabled: false`. Encenderlos obliga a que el servicio alcance
el socket de Docker —una decisión de privilegio, porque el grupo `docker` equivale a
root— y hoy la unit afirma explícitamente lo contrario (`SupplementaryGroups=docker`
ausente). Cambiar esa afirmación es parte del trabajo, no un efecto colateral.

**S3.** Frescura de backups y timer de prune. El plan dice: "Chequeo de frescura de
backups de ambos directorios + alerta si falla el timer de prune → une Guardián con
oranpi sin duplicar nada." Un backup que existe pero está viejo tiene que alertar, en
`/var/backups/guardianrs/postgres` y en `/var/backups/oranpi/<workspace>/<target>`;
y la falla de `oranpi-backup-prune.service` tiene que alertar. Ni re-dump ni segunda
implementación de la rotación: se observa lo que el otro ya escribe.

**S4.** Off-site. El plan dice: "Off-site (o al menos alerta de que no hay off-site)."
Y el usuario agregó: "si por alguna razon el oranpi servidor falla el disco principal
el M2 podriamos tener una opcion de respaldo de la bases de datos en otro lado ? nube o
de alguna manera que recomiendas". Las copias verificadas tienen que salir del equipo
cifradas antes de salir, hacia un destino que siga siendo gratis al volumen actual; y
que esa copia falte o esté vieja tiene que ser observable desde afuera del Pi. Destino
elegido (L7): Backblaze B2 con `restic`.

**S5.** Estado legible y silencios. El plan dice: "Prometheus/estado JSON + silences
para operar sin ruido." El estado tiene que poder leerse sin Discord, y una condición
conocida tiene que poder silenciarse sin apagar la regla.

**S6.** No duplicar el backup de `oranpi`. El plan dice: "Extender backups a Neo4j/SQLite
si querés que los dos sistemas tengan copia de todo (o que Guardian invoque el runner de
oranpi para no reimplementar)." El runner de `oranpi` ya verifica integridad, rota y
escribe `.meta.json`: Guardian observa o dispara, nunca reimplementa.

**S8.** Colector systemd (concreta S1). `systemd.enabled: true` con
`systemd.units: [<unit>...]`; `enabled` con la lista vacía, o un unit repetido, es
error de arranque. Lee `ActiveState` por D-Bus, nunca por shell. Escala del valor:
`active` = 0, `activating`/`reloading`/`deactivating` = 1, cualquier otro
(`failed`, `inactive`, `dead`, o un unit que systemd no conoce) = 2; si D-Bus no
responde, cada unit vigilado se reporta en 2. Métrica `systemd_unit_state`, una por
unit, con `instance` = nombre del unit y `state` = el `ActiveState` crudo. Umbrales
`systemd_unit_warning` (1.0) y `systemd_unit_critical` (2.0).

**S9.** Colector HTTP (concreta S1). `http.enabled: true` con
`http.targets: [{name, url, expected_status?, timeout_secs?}]`; `enabled` con lista
vacía, nombre repetido, `name` no seguro, URL que no sea `http://` o `https://` con
host, `expected_status` fuera de 100..=599 o `timeout_secs` 0 son error de arranque.
Valores por defecto: `expected_status` 200, `timeout_secs` 5. Métrica
`http_probe_failures`, una por target, con `instance` = nombre del target y nunca la
URL. Tres intentos por ciclo con corte al primer éxito, así un fallo suelto no
alerta. Éxito = el código de estado es igual a `expected_status`; error de
transporte o timeout = fallo. No sigue redirecciones. Umbrales `http_probe_warning`
(2.0) y `http_probe_critical` (3.0).

**S10.** Frescura de backups (concreta S3). `backups.enabled: true` con
`backups.sources: [{name, directory, suffix}]`; `enabled` con lista vacía, nombre
repetido, `name` no seguro, `directory` no absoluto, `suffix` vacío o con `/` o
controles son error de arranque. Métrica `backup_age_hours`, una por fuente,
`instance` = nombre de la fuente y `state` = `ok` o `missing`; valor = horas desde
la mtime del archivo más nuevo de `directory` cuyo nombre termina en `suffix`, y
8760 (un año) si no hay archivo o el directorio no se puede leer. Umbrales
`backup_age_warning` (26.0) y `backup_age_critical` (50.0). El colector es
read-only: no hace dump, no rota, no ejecuta shell y no bloquea el runtime.

**S11.** Falla del oneshot de prune (concreta S3). `systemd.result_units: [<unit>...]`
vigila la propiedad `Result` de units oneshot: 0 si `success`, 2 si cualquier otro
valor (por ejemplo `exit-code`), `state` = `Result` crudo e `instance` = nombre del
unit; D-Bus ilegible → 2 y `state` = `unknown`. `enabled` con `units` y
`result_units` ambas vacías es error, y un unit repetido en cualquiera de las dos
listas (o en las dos) es error. `configs/guardian.yaml` vigila
`oranpi-backup-prune.service` y `oranpi-backup.service`.

**S7.** El equipo muerto no se lleva la recuperación. El usuario pregunta: "el dico puede
romperse es algo natural y perdemos todo ?" La frase de recuperación, la credencial del
destino y el runbook de restauración viven fuera del Pi, y la alarma de "los backups se
detuvieron" se dispara desde fuera del Pi, porque Guardian muere con el equipo.

## Tasks

| ID | Spec | Ruta | Qué |
| --- | --- | --- | --- |
| T1 | S1, S8 | inline | Colector `systemd` por D-Bus (no shell): `systemd_unit_state` por unit vigilado |
| T2 | S1, S9 | inline | Colector `http`: `http_probe_failures` por target, 3 intentos con corte al primer éxito |
| T3 | S2 | inline | Decidir privilegio del socket, `docker.enabled: true`, unit y el test de producción que afirma lo contrario |
| T4 | S3, S10 | inline | Colector `backups`: `backup_age_hours` por fuente (6 fuentes del Pi), sin dump ni rotación propios |
| T5 | S3 | inline | Fallo del timer de prune como alerta; agregar en repo B el timer de backup que hoy no existe |
| T6 | S4, S7 | inline | Off-site con `restic` sobre B2 nativo (sin `rclone`): repo cifrado + retención + timer systemd + ping a dead-man switch externo + kit de recuperación fuera del Pi |
| T7 | S5 | inline | Estado JSON/Prometheus en localhost y silencios con vencimiento |
| T8 | S6 | inline | Backups de Neo4j/SQLite: Guardian observa, repo B conserva el runner |
| T9 | S11 | inline | `systemd.result_units`: `Result` de los oneshot (`oranpi-backup.service`, `oranpi-backup-prune.service`) como alerta |

## Log

**L1** (pedido original):

> estando parados en el poryecto de Guardian podriamos hacer lo que se planeo en otro proyecto que venianos hablando MCP orangpi y deberiamos hcaer esto aca planear como hacerlo mira :
>
>  Prioridad que yo marcaría (de menor a mayor esfuerzo):
>  1. Colector systemd + HTTP y activar Docker → cubre la ceguera más grande con poco código.
>  2. Chequeo de frescura de backups de ambos directorios + alerta si falla el timer de prune → une
>     Guardián con oranpi sin duplicar nada.
>  3. Off-site (o al menos alerta de que no hay off-site).
>  4. Prometheus/estado JSON + silences para operar sin ruido.
>  5. Extender backups a Neo4j/SQLite si querés que los dos sistemas tengan copia de todo (o que Guardian invoque el runner de oranpi para no reimplementar).
>
>  Si querés, lo próximo es llevar esto a un odd/tasks/ del repo Guardian_Orangpi como backlog
>  priorizado (sin tocar código todavía)

**L2** (pedido agregado por el usuario, off-site ante la muerte del M2):

> Podriamos ver la manera de que si por alguna razon el oranpi servidor falla el disco principal el M2 podriamos tener una opcion de respaldo de la bases de datos en otro lado ? nube o de alguna manera que recomiendas , el dico puede romperse es algo natural y perdemos todo ?
> Tal vez algun vpn que hay hoy gratis para ese resapldo ? creo que google tiene podrimaos investigarlo luego de que el explorador termine su trabajo ?

**L3** (evidencia, exploración de los dos repos):

- Sin estado legible: `MetricSnapshot` no es `Serialize` y no hay listener HTTP; las métricas salen por `tracing`, Discord y el digest (`src/metrics/types.rs:78-84`, `src/notifiers/log.rs:38-95`, `src/services/orchestrator.rs:487-560`).
- Docker existe y está apagado sólo por bandera: `configs/guardian.yaml:25`, `src/main.rs:75-81`, `src/config.rs:115`; `bollard` ya es dependencia (`Cargo.toml:23`); `tests/production_config.rs:108-111` afirma que la unit no tiene `SupplementaryGroups=docker`.
- No hay chequeo de edad de backups existentes: la verificación cubre sólo el dump recién hecho (`src/services/maintenance/backup_task.rs:150-238`); el estado persiste última corrida, no frescura (`src/services/maintenance/state.rs:30-39`).
- Silencio, mute o cooldown no existen en `src/alerts/`; sólo `startup_grace` (`src/services/orchestrator.rs:529-543`) y el silencio de éxito del mantenimiento (`src/services/maintenance/outcome.rs:85-102`).
- `oranpi` ya tiene runner y verificación: `/usr/local/libexec/oranpi-backup.sh run <ws> [tgt]`, config `/etc/oranpi/backup-targets.conf`, destino `/var/backups/oranpi/<ws>/<tgt>`, `.sha256` y `.meta.json` por backup, rotación dentro del mismo script (`deploy/oranpi_backup.sh:151-168,322-355,493-546`).
- `oranpi` no tiene timer de backup: sólo existe `oranpi-backup-prune.timer` (`OnCalendar=*-*-* 04:15:00`, `Persistent=true`); los backups se disparan por el gatekeeper SSH/MCP (`deploy/oranpi-backup-prune.timer:1-11`, `deploy/secure_gatekeeper.sh:186-198`). El prune no deja más registro que el journal del oneshot.
- No hay off-site: el spec lo declara fuera de alcance y avisa que local en el mismo Pi no cubre falla de hardware (`docs/specs/008-docker-db-backups.md:322-325`). Tampoco hay endpoint de salud en repo B (MCP por stdio, `src/mcp_oranpi/server.py:20-21`).
- Registro de la exploración: `L3` es la foto al 2026-12-28; no se verificó el estado instalado en el host (sólo el árbol de ambos repos).

**L4** (decisión de diseño, no pedida explícitamente): los colectores nuevos no ejecutan
shell (`AGENTS.md`: "No shell execution inside collectors"). Systemd se consulta por
D-Bus y HTTP por cliente HTTP. El envío off-site tampoco vive dentro del daemon: corre
como script + timer systemd para que un fallo del daemon no detenga la copia.

**L5** (recomendación, pendiente de elección del usuario): cliente `restic` (cifra y
deduplica del lado del Pi, con retención) hacia un destino gratuito al tamaño actual —
Backblaze B2 10 GB siempre gratis, o Google Drive 15 GB vía `rclone`—, ping a un
dead-man switch externo (healthchecks.io, plan gratuito de 20 jobs, verificado), y
`Tailscale` Personal (gratis, 6 usuarios, dispositivos ilimitados, verificado) sólo si
hay una segunda máquina encendida donde empujar. La VPN no almacena: es el caño, no el
destino. Límites de R2 y Drive no verificados en vivo; B2, healthchecks.io y Tailscale
sí (`backblaze.com/cloud-storage/pricing`, `healthchecks.io/pricing/`,
`tailscale.com/pricing`).

**L6** (hecho): este documento es el backlog priorizado pedido en L1; no se tocó código.

**L7** (decisión del usuario, destino off-site): la opción elegida es

> 1. Backblaze B2 (10 GB gratis) con restic

Consecuencia: S4 fija el destino; T6 usa el backend B2 nativo de `restic` (sin
`rclone`). El bucket y la application key se crean fuera del repo y el script los lee
de un env file en el Pi; la frase de `restic` vive en el kit de recuperación fuera del
Pi (S7).

**L8** (medición previa, hecha antes de implementar T1/T2): `/var/backups/oranpi` en
el Pi pesa **8.9M** (`bookgraph/graph` 6.1M, `nutricion_ayuda/primary` 1.5M,
`nutricion_ayuda/engram` 900K, `pedidos_multi/primary` 196K, `web_2r/primary` 216K),
medido por SSH como `gonzalo@gonpatri`. `/var/backups/guardianrs` es `0700
guardianrs` y no se pudo leer sin `sudo` (pide contraseña), así que su tamaño queda
pendiente de confirmar en el host. Con 8.9M el peso no es obstáculo para B2 (10 GB)
ni para Drive (15 GB); Google Drive con una cuenta sin uso es alternativa válida si
B2 se cae por tarjeta.

**L11** (decisión de diseño, no pedida explícitamente): `Result` se vigila en una
lista aparte (`result_units`) en vez de cambiar `units` de strings a objetos, para
que la config existente siga cargando; reusa `systemd_unit_state` (misma regla,
mismo umbral 2.0, misma identidad `instance`), así un fence del oneshot es crítico
sin una métrica nueva. Un timer `active` no dice si el oneshot falló: por eso hace
falta esto, y `oranpi-backup.service` entra también para que una noche sin backup
alerte en minutos y no a las 26 h.

**L10** (decisión de diseño, no pedida explícitamente): S10 usa `suffix` y no glob
para no sumar un crate de patrones: guardianrs escribe `.dump` y oranpi escribe
`.meta.json` por último; el valor 8760 (= un año) para una fuente faltante entra
como crítico con los umbrales por defecto y no necesita un `Option`. Requisito
operativo que el código no puede resolver: el usuario `guardianrs` no puede leer
`/var/backups/oranpi` (0700 gonzalo), así que o se le da ACL de lectura en el Pi o
esa fuente reporta 8760 y alerta — y `oranpi` hoy no tiene timer de backup (T5).

**L9** (decisión de diseño, no pedida explícitamente): S8 y S9 fijan el contrato de
T1 y T2. systemd se lee por D-Bus (`zbus`, dependencia sólo para
`cfg(target_os = "linux")`) porque `AGENTS.md` prohíbe shell dentro de un colector;
la identidad de la alerta es la etiqueta `instance` que ya está en
`IDENTITY_LABELS`, y no una etiqueta nueva, para que dos units no colisionen en el
tracker; `systemd_unit_state` usa escala 0/1/2 para encajar en la validación
`warning < critical`; HTTP replica el conteo de 3 intentos de PostgreSQL. Los units y
endpoints del `configs/guardian.yaml` son los verificados vivos en el Pi
(`docker.service`, `oranpi-backup-prune.timer`, `tailscaled.service`; 8550, 8552,
4322, 8002 devuelven 200).
