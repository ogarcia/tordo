<div align="center">

<img src="static/favicon.svg" alt="Tordo" width="128" height="128">

# Tordo

**Tu propio catálogo navegable de películas y series enlazadas con [Rucio](https://github.com/ogarcia/rucio)**

*Un índice ordenado de tu catálogo — estático, local, tuyo.*

[![Build](https://img.shields.io/github/actions/workflow/status/ogarcia/tordo/container.yml?branch=master&style=for-the-badge&label=build&logo=githubactions&logoColor=white)](https://github.com/ogarcia/tordo/actions/workflows/container.yml)
[![Imagen de contenedor](https://img.shields.io/badge/imagen-ghcr.io-2496ed?style=for-the-badge&logo=docker&logoColor=white)](https://github.com/ogarcia/tordo/pkgs/container/tordo)
[![Licencia: GPL v3](https://img.shields.io/badge/licencia-GPL--3.0-8257e6?style=for-the-badge)](LICENSE)
<br>
[![Rust](https://img.shields.io/badge/Rust-binario%20est%C3%A1tico-e66100?style=for-the-badge&logo=rust&logoColor=white)](#construir)
[![SQLite](https://img.shields.io/badge/SQLite-incluido-003b57?style=for-the-badge&logo=sqlite&logoColor=white)](#importar-desde-una-base-de-datos-rucio)
[![TMDB](https://img.shields.io/badge/TMDB-metadatos-01b4e4?style=for-the-badge&logo=themoviedatabase&logoColor=white)](https://www.themoviedb.org/)
[![HTML estático](https://img.shields.io/badge/salida-HTML%20est%C3%A1tico-8257e6?style=for-the-badge)](#cómo-funciona)

[Cómo funciona](#cómo-funciona) · [Construir](#construir) · [Importar](#importar-desde-una-base-de-datos-rucio) · [Contenedor](#contenedor)

[English](README.md) · **Español**

</div>

---

Crea tu propio catálogo navegable de películas y series enlazadas con
[Rucio](https://github.com/ogarcia/rucio). Es un pequeño generador de sitios
estáticos: describes cada título en un fichero TOML, obtiene los metadatos y las
carátulas de [TMDB](https://www.themoviedb.org/) y genera un conjunto local de
páginas HTML que abres en tu navegador — un índice ordenado de tu propio
catálogo, para tu uso.

## Cómo funciona

Cada entrada es un fichero TOML en `content/` que describe su `type`/`id` de
TMDB y una lista plana de `[[releases]]` (cada uno un conjunto de enlaces Rucio
con metadatos opcionales de fuente/resolución/hdr/códec/idioma/… que se
normalizan en insignias, y su propia `date`). La posición de una entrada en la
portada es la más reciente de las fechas de sus releases, así que añadir enlaces
la vuelve a sacar como actualizada. Mira [`examples/`](examples/) para una
entrada documentada al completo; cuando `content/` no tiene ninguna entrada se
renderizan esos ejemplos, de modo que un clon recién hecho ya muestra una demo.
`content/` se recorre de forma **recursiva**, así que su organización es libre —
`tordo import` coloca las entradas en `content/tv/` y `content/movies/`, pero
vale plano o cualquier otra disposición.

Al construir, el generador obtiene los datos de TMDB (cacheados en `cache/`) y
renderiza la portada más una página de detalle por entrada en `dist/`. El
resultado son ficheros estáticos: abre `dist/index.html` en tu navegador. La
búsqueda, la ordenación y el filtrado por género, etiqueta o calidad se ejecutan
en el navegador, así que nada necesita un servidor. Los géneros de TMDB se
convierten en chips de etiqueta navegables de forma automática y la resolución de
cada release en una faceta de calidad; cada ficha puede añadir sus propias `tags`
editoriales encima. Las etiquetas/géneros se combinan con AND y las calidades con
OR; las facetas entre sí siempre con AND.

## Construir

`tordo` tiene siete comandos: `generate` (construir el sitio, el que se usa por
defecto si no indicas ninguno), `import`, `extract`, `merge`, `check-cache`,
`repair` y `consolidate` (ver más abajo). `cargo run` equivale a `cargo run --
generate`:

```sh
export TMDB_READ_TOKEN=...   # token de lectura v4 de TMDB (o TMDB_API_KEY)
cargo run                    # == tordo generate; salida en dist/
```

Las entradas cuyo payload de TMDB ya está cacheado se construyen sin clave ni
red. El token es gratis: crea una cuenta en TMDB y copia tu **Read Access Token**
(v4) de la API en [Ajustes → API](https://www.themoviedb.org/settings/api) — o usa
la **API Key** v3 como `TMDB_API_KEY`.

Copia antes `config.example.toml` a `config.toml` (ver Configuración). Tu
catálogo — su `config.toml`, `content/` y `cache/` — puede vivir en su propio
directorio; apunta el build hacia él con `CATALOG_DIR` (un catálogo también
puede traer su propia imagen de vista previa, vía `og_image`):

```sh
CATALOG_DIR=/ruta/al/catalogo cargo run
```

Sin `CATALOG_DIR` el build lee este directorio (y recurre a `config.example.toml`
cuando no hay `config.toml`, renderizando la demo). Tu `config.toml`, `content/`
y `cache/` describen exactamente qué hay en tu catálogo — ten cuidado de no
compartir su contenido.

## Importar desde una base de datos Rucio

`tordo import` lee la tabla `shared_files` de una base de datos Rucio, agrupa los
ficheros de vídeo compartidos en obras, resuelve cada una contra TMDB y escribe
las entradas `content/<tipo>-<id>.toml` correspondientes — deduplicando contra lo
que ya existe:

```sh
export TMDB_READ_TOKEN=...
cargo run -- import          # pregunta por la base de datos y el directorio de contenido
```

Sin `--db`, se usa la propia base de datos del daemon de Rucio. Flags útiles:
`--content DIR`, `--plan` (vista previa sin red), `--dry-run` (consulta TMDB, no
escribe), `--auto` (salta las coincidencias dudosas), `--limit N`; `tordo import
--help` los lista todos.

### Hand-off sin credencial de TMDB

`tordo extract enlaces.json` agrupa la base de datos en obras y escribe sus
enlaces y detalles de release en un fichero compacto, **sin conexión ni TMDB**.
Quien sí tenga credencial lo resuelve en fichas con `tordo import
--from-links-file enlaces.json` (mutuamente excluyente con `--db`). Los enlaces
que ya están en el catálogo de destino se omiten, así que reimportar es seguro.

### Hand-off como fichas resueltas

`tordo import --to-file paquete.json` resuelve contra TMDB pero escribe todas las
fichas en un único fichero compacto en vez de en el directorio de contenido. Se
lo pasas a quien mantiene el catálogo, que lo incorpora con `merge` (abajo), sin
necesidad de compartir el catálogo. Ambos ficheros son JSON minificado, fáciles
de distribuir.

## Fusionar contenido

`tordo merge <BASE> <OTRO>` incorpora entradas en `BASE` cotejando por hash de
enlace: cada entrada de `OTRO` se añade, y para las que ya existen solo se
incorporan los enlaces **nuevos** — no se sobrescribe nada. `OTRO` puede ser un
**directorio de contenido o un fichero de paquete** de `import --to-file`. `BASE`
puede estar vacío o no existir (se crea), así que un paquete puede arrancar un
catálogo desde cero. Usa `--dry-run` para previsualizar los cambios.

```sh
cargo run -- merge content ../otro-catalogo/content   # otro directorio
cargo run -- merge content paquete.json               # un paquete recibido
cargo run -- merge catalogo-nuevo paquete.json        # arrancar desde un paquete
```

## Contenedor

Una imagen ya construida empaqueta `tordo` y sus recursos, así que puedes ejecutar
cualquiera de sus comandos sin tener Rust instalado. Monta el catálogo en
`/catalog`:

```sh
docker run --rm -v "$PWD:/catalog" ghcr.io/ogarcia/tordo          # generate
docker run --rm -v "$PWD:/catalog" ghcr.io/ogarcia/tordo import   # import
```

`generate` lee `/catalog/config.toml`, `/catalog/content/` y `/catalog/cache/` y
escribe `/catalog/dist/`. Añade `-e TMDB_READ_TOKEN=...` cuando alguna entrada
aún no esté cacheada.

## Caché de TMDB

Para ser buen ciudadano con la API, los payloads se cachean en `cache/` y se
reutilizan:

- **Películas y series finalizadas** (`Ended`/`Canceled`) se obtienen **una vez**
  y no se refrescan automáticamente.
- **Series en emisión** se refrescan cuando su caché supera los
  `tmdb_refresh_days` (30 por defecto). El momento de la obtención se guarda
  dentro del JSON cacheado (`_fetched_at`), así sobrevive a los checkouts de git
  (los mtime de fichero no).

Un refresco fallido (sin red/credencial) recurre a la copia cacheada en vez de
romper el build. Dos flags fuerzan un refresco:

```sh
cargo run -- generate --refresh-live   # re-obtener solo series en emisión
cargo run -- generate --refresh-all    # re-obtener todo
```

Un catálogo totalmente cacheado se construye sin red, así que commitear el
payload de cada entrada en `cache/` permite que un build de CI publique sin
credencial. `tordo check-cache` lista las entradas cuyo payload no está
commiteado (p. ej. una añadida por un commit vía web); por defecto es informativo
y con `--strict` termina con código distinto de cero, para condicionar un build:

```sh
cargo run -- check-cache            # informativo: lista entradas sin caché
cargo run -- check-cache --strict   # código ≠ 0 si falta alguna
```

### Reparar ids de TMDB muertos

Un id de TMDB puede quedar muerto (HTTP 404) cuando el registro se borra o se
fusiona, o cuando una entrada se fichó con el tipo de medio equivocado.
`generate` salta esas entradas (y las lista), dejándolas sin cachear. `tordo
repair` sondea solo las entradas sin caché —así que ejecuta `generate` antes y
ese conjunto son justo los ids muertos—, busca en TMDB por el título del fichero
el id vigente (probando también el otro tipo de medio) e informa de los
candidatos. `--fix` aplica los remapeos con confianza: reescribe el `id` (y el
`type` cuando el acierto es del otro tipo) y renombra el fichero para que
coincida, sin pisar una entrada existente.

```sh
cargo run -- repair                 # informa de ids muertos y su remapeo sugerido
cargo run -- repair --fix           # aplica los remapeos con confianza y genera
```

### Consolidar releases partidos

Un mismo rip puede acabar partido en varios bloques `[[releases]]` cuando el
nombre de un capítulo está tageado distinto que el de sus hermanos —le falta el
tag de subtítulos, de idioma de audio o de códec que llevan los demás, o lleva
los mismos tags en otro orden—, así que se queda descolgado en un bloque
propio. `tordo consolidate` vuelve a unir esos bloques casi idénticos: dentro de
una temporada y un contenedor agrupa los bloques cuyos tags no entran en
conflicto (ningún campo con dos valores reales distintos) y cuyos episodios son
disjuntos, y conserva los metadatos del bloque mayoritario (el que tiene más
episodios), de modo que un tag suelto mal puesto nunca reetiqueta una temporada
entera. Los bloques con tags en conflicto real (p. ej. dos idiomas de audio
distintos) se dejan para revisión manual, igual que los que cubren los mismos
episodios (otro rip). Solo reagrupa enlaces, nunca descarta ninguno. Local, sin
TMDB.

`import` y `merge` ya lo aplican a las fichas que escriben, así que un capítulo
descolgado se pliega en la misma pasada —rara vez hace falta el comando a mano—.
Pásales `--no-consolidate` para omitirlo y conservar la agrupación cruda. Usa el
comando para repasar el catálogo entero de una vez (p. ej. tras editar fichas a
mano):

```sh
cargo run -- consolidate            # une los releases partidos in situ
cargo run -- consolidate --dry-run  # previsualiza qué cambiaría
```

## Configuración

Copia `config.example.toml` a `config.toml` y pon el `title` del catálogo y el
`lang` de interfaz/contenido (los textos de interfaz están en
`i18n/<lang>.toml`). La clave de API nunca se guarda en el config. Todo lo demás
del fichero es opcional.

## Variables de entorno

| Variable | Comando | Para qué |
|---|---|---|
| `TMDB_READ_TOKEN` | generate, import, repair | token de lectura v4 de TMDB (preferido) |
| `TMDB_API_KEY` | generate, import, repair | clave de API v3 de TMDB (alternativa) |
| `CATALOG_DIR` | generate, repair, consolidate | directorio con `config.toml`, `content/`, `cache/` (por defecto: directorio actual) |
| `CATALOG_OUT` | generate | directorio de salida del sitio construido (por defecto: `dist`) |
| `RUCIOD_DB_PATH` | import | ruta explícita a la base de datos Rucio |
| `RUCIOD_BASE_DIR` | import | directorio base con `rucio.db` (si `RUCIOD_DB_PATH` no está) |
| `NO_COLOR` / `FORCE_COLOR` | import, repair, consolidate | desactivar / forzar el color en terminal |

La credencial de TMDB también se puede pasar con `--tmdb-token`/`--tmdb-key`, y la
base de datos con `--db`. Cuando no se indica ninguna ruta de base de datos (ni
`--db` ni estas variables), `import` busca la base de datos por defecto del daemon
de Rucio. En el contenedor se indican con `-e NOMBRE=valor`.
