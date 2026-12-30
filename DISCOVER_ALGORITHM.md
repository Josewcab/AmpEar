> **Idioma:** **Español** | [English](DISCOVER_ALGORITHM.en.md) · **Proyecto:** [AmpEar](README.md) · **Autor:** Jose Cabrera (*AmaruDev*)

# Algoritmo de Radio Musical Anclada a Semilla sin Cuentas (*Selfish Seed Radio*)

**Especificación técnica y de arquitectura del motor `Descubrir` de AmpEar (`ALGO_VERSION = v3`)**

---

## Resumen

La mayoría de los sistemas de radio musical a partir de una canción dependen de perfiles históricos de usuario, *embeddings* propietarios entrenados a gran escala o caminatas aleatorias sobre grafos de «artistas relacionados». Cuando se intenta construir una radio musical **sin cuentas, sin cookies y sin telemetría** (*zero-account / local-first*), los enfoques ingenuos sufren cuatro fallos estructurales bien conocidos:

1. **Deriva transitiva en grafos de similitud:** si el artista semilla $A$ se relaciona con $B$, y $B$ con $F$, asumir transitividad ($A \to B \to F \implies A \sim F$) provoca que en 2–3 saltos la estación derive hacia géneros completamente ajenos.
2. **Sesgo de mega-hubs y distorsión por un único éxito viral:** artistas con cientos de millones de oyentes (o un único hit global fuera de su estilo habitual) dominan cualquier grafo abierto de co-escucha y absorben escenas más pequeñas.
3. **Dilución taxonómica y ruido de metadatos:** etiquetas genéricas paraguas (`pop`, `rock`, `latin`) y listas enciclopédicas largas (8+ géneros por artista) permiten que artistas dispares compartan una etiqueta marginal y se cuelen en la estación.
4. **Contaminación de catálogo:** versiones en directo, acústicas, karaoke, remixes de club y colaboraciones con artistas ajenos a la escena degradan la coherencia sonora incluso cuando el artista elegido es correcto.

Este documento describe la arquitectura implementada en Rust dentro de AmpEar ([`seed_graph.rs`](src-tauri/src/seed_graph.rs), [`discover_ranker.rs`](src-tauri/src/discover_ranker.rs), [`artist_radio.rs`](src-tauri/src/artist_radio.rs), [`tag_providers.rs`](src-tauri/src/tag_providers.rs) y [`listenbrainz.rs`](src-tauri/src/listenbrainz.rs)) para resolver estos cuatro problemas de forma **determinista, auditable y 100 % anónima**, sin requerir cuentas de usuario ni modelos de aprendizaje profundo.

---

## 1. Visión general de la arquitectura

El motor separa el problema en **cinco capas desacopladas**, evitando mezclar topología del grafo, ontología de géneros, popularidad y selección probabilística en una sola heurística opaca:

```mermaid
flowchart TD
    S["Semilla inmutable A (pista / artista inicial)"] --> T["1. Consenso Taxonómico Multi-Fuente (Wikidata P136/P434 · MusicBrainz · iTunes · Vecinos)"]
    S --> G["2. Grafo de Semilla Egoísta (SeedAnchoredGraph · Validación directa X -> A)"]
    S --> LB["Señal opcional comunitaria (ListenBrainz Labs · anónima · <= Top 15)"]

    T --> P["Perfil de Estación (own_tags vs. neighborhood_tags · anti-dilución)"]
    G --> R["3. Ranker Agnóstico depth-free: Score(x) = G(x) + A(x) + C(x) + S(x)"]
    P --> R
    LB --> R

    R --> E["4. Compuerta Intrínseca + Muestreo Exponencial Suave w(i)"]
    E --> K["5. Selección de Pista Limpia (pesos 5-4-3-2-1 · sin Alt-Versions ni Feats ajenos)"]
    K --> OUT["Cola de Radio Coherente + Snapshot Local (discover_pool.json)"]
```

---

## 2. El Grafo de «Semilla Egoísta» (`SeedAnchoredGraph`)

Implementación: [`src-tauri/src/seed_graph.rs`](src-tauri/src/seed_graph.rs)

El problema central de cualquier expansión multi-salto en un grafo de artistas relacionados es que la similitud musical **no es transitiva**. Para explotar candidatos descubiertos en profundidad ($d_2, d_3, \dots$) sin permitir deriva semántica, `SeedAnchoredGraph` introduce una separación conceptual estricta entre dos tipos de relación:

* **Aristas de descubrimiento ($u \to v$):** se usan exclusivamente para proponer nuevos candidatos a explorar.
* **Validación contra semilla ($x \to A$):** condición de entrada al grafo aceptado, evaluada siempre de forma directa frente a la semilla inmutable $A$.

### Las 7 invariantes formales del grafo

1. **Inmutabilidad de la semilla:** el núcleo $A$ (`seed_key`, `seed_browse_id`) jamás cambia durante el ciclo de vida del grafo.
2. **Prohibición de transitividad:** $A \to B$ y $B \to F$ **nunca** sustituyen un enlace directo con $A$. Todo nodo descubierto en profundidad $\ge 2$ entra en estado `Pending` (`~A?`).
3. **Validación directa universal:** cada candidato $x$ se valida inspeccionando si su propia lista de vecinos relacionados contiene a $A$ ($x \to A$).
4. **Poda estricta de nodos sin enlace (`NoDirectEdge`):** un candidato validado sin arista directa de vuelta a $A$ pasa a `NoDirectEdge` (`~Ax`) y **nunca se expande**, cortando en seco cualquier cadena de deriva.
5. **Idempotencia:** ningún nodo ya validado (`validated_nodes`) vuelve a procesarse. Se permite como máximo **un único reintento cross-región** (`retry_alternate_region_once`) por nodo `NoDirectEdge` para mitigar rotaciones regionales de carruseles sin riesgo de bucles infinitos.
6. **Exploración multi-profundidad arbitraria:** los nodos aceptados en profundidad $d$ pueden descubrir nuevos candidatos en profundidad $d+1$.
7. **Invariancia respecto a la profundidad:** el criterio de validación contra $A$ es idéntico en $d_2$, $d_3$ o $d_k$; la profundidad nunca relaja ni endurece la condición.

### Metadatos y bono de enriquecimiento (`SeedGraphNodeMeta`)

El grafo no decide en solitario la lista final; expone metadatos puros consumidos por el ranker externo:

| Relación con la semilla $A$ | Etiqueta | Estado | Bono $S_{\text{graph}}$ | Interpretación |
| :--- | :---: | :--- | :---: | :--- |
| Bidireccional directa ($A \leftrightarrow x$) | `A<->` | `Accepted` | `+18` | Afinidad recíproca verificada en ambos sentidos |
| Enlace de vuelta verificado ($x \to A$, cualquier profundidad) | `->A` | `Accepted` | `+14` | Descubierto a distancia $\ge 2$ pero apunta directamente a $A$ |
| Vecino directo de la semilla ($A \to x$) | `A->` | `Accepted` | `+6` | Relación saliente directa desde $A$ aún no mutua |
| Pendiente de validar | `~A?` | `Pending` | `+5` | Neutro: el presupuesto de red nunca penaliza candidatos sin sondear |
| Validado sin enlace directo | `~Ax` | `NoDirectEdge` | `0` | Sin bono y excluido de toda expansión posterior |

---

## 3. Perfilado Taxonómico Multi-Fuente y Anti-Dilución

Implementación: [`src-tauri/src/tag_providers.rs`](src-tauri/src/tag_providers.rs) y [`src-tauri/src/discover_ranker.rs`](src-tauri/src/discover_ranker.rs)

### 3.1 Consenso multi-fuente sin cuentas

Para construir la identidad musical de la semilla sin depender de una sola base de datos (frecuentemente incompleta o ruidosa), el sistema agrega votos normalizados desde ontologías públicas y catálogos abiertos:

* **Wikidata:** propiedad `P136` (*genre*) y propiedad `P434` (*MusicBrainz artist ID*), con caché global de QIDs de género y limitación de concurrencia (`Semaphore(3)`).
* **MusicBrainz:** búsqueda rápida + consulta profunda de artista/grabación, con saneamiento estricto contra tags basura o maliciosos.
* **iTunes Search API:** género principal y década más temprana de publicación del tema.
* **Consenso de vecinos de catálogo:** frecuencias normalizadas de géneros verificados entre los vecinos inmediatos de la semilla.
* **ListenBrainz Labs (opcional y degradable en silencio):** filtrado colaborativo comunitario anónimo basado en sesiones reales, solo aceptado si supera un umbral mínimo de densidad (`MIN_LB_NEIGHBORS = 8`) y acotado estrictamente al Top 15 (`LB_TOP_INJECT_LIMIT = 15`) para evitar la deriva hacia mega-hubs globales en rangos bajos.

### 3.2 Separación `own_tags` vs. `neighborhood_tags` (`StationTagProfile`)

Mezclar los géneros propios de la semilla con los géneros frecuentes de sus vecinos destruye la precisión (por ejemplo, que los vecinos de una banda de *thrash metal* introduzcan `hard rock` como género primario). Por ello `build_station_tag_profile` mantiene dos espacios separados:

* **`own_tags`:** etiquetas manuales del usuario + géneros específicos propios de la semilla (`P136`), encabezados por un **Tag Primario #1 inmutable**.
* **`neighborhood_tags`:** etiquetas presentes en los vecinos pero ausentes en la semilla, ponderadas mediante una rampa suave:

$$w_{\text{nbr}}(\text{frac}) = \operatorname{clamp}\!\left(\frac{\text{frac} - 0.30}{0.20},\; 0,\; 1\right)$$

**Reglas de protección estructural:**
* **Promoción acotada para semillas pobres:** si la semilla tiene $< 2$ subgéneros específicos propios en Wikidata, se promueve **como máximo 1** etiqueta específica del vecindario con $\text{frac} > 0.50$ que comparta `GenreFamily` con un tag propio.
* **Anti-dilución de paraguas ajenos:** cuando existe $\ge 1$ subgénero específico, cualquier etiqueta paraguas perteneciente a una familia ajena al primario se elimina de `own_tags`.
* **Protección contra listas enciclopédicas extensas (*Tail Match*):** si un artista declara $\ge 5$ géneros en Wikidata, solo sus 3 primeros géneros forman su núcleo (`core_tags`); las coincidencias en índices $\ge 3$ se degradan automáticamente a *tail match* (tope `72`, nunca `Primary` y sin bono de doble subgénero).
* **Ratio de géneros ajenos independiente del orden (`foreign_specific_ratio`):** fracción de los subgéneros específicos del artista que caen fuera de las familias de `own_tags`, inmune a reordenamientos arbitrarios en Wikidata.

---

## 4. Ranker Agnóstico de Artistas (*Depth-Free*) y Corrección Viral

Implementación: [`src-tauri/src/artist_radio.rs`](src-tauri/src/artist_radio.rs)

Una decisión clave de diseño es que el ranking final de un artista es **completamente independiente de la profundidad de descubrimiento** (*depth-free*): un artista descubierto en $d_2$ con encaje estilístico perfecto y enlace `->A` no queda penalizado frente a un vecino mediocre de $d_1$.

El puntaje total se descompone en cuatro componentes aditivos e interpretables (`AgnosticScoreBreakdown`):

$$\text{Score}(x) = G(x) + A(x) + C(x) + S(x)$$

### 4.1 Afinidad de género $G(x)$ y compuertas de protección

| Clasificación (`ArtistStyleFit`) | Puntuación base | Condición |
| :--- | :---: | :--- |
| `Primary` | `100` (`+10` si $\ge 2$ subgéneros propios en *core*) | Coincide en *core* con etiqueta manual o primario `#1` |
| `Secondary` (específico) | `96` (`+10` si $\ge 2$ subgéneros propios en *core*) | Coincide en *core* con otro subgénero específico propio |
| `Secondary` (paraguas / implícito / *tail*) | `72` | Coincide con paraguas de misma familia o en índice $\ge 3$ |
| `Compatible` | $\max(42_{\text{familia}},\; \lfloor 42 \cdot w_{\text{nbr}} \rceil)$ | Comparte familia o etiqueta de vecindario |
| `Unknown` | `16` (`64` si `A->`, `72` si `A<->`) | Sin `P136` en Wikidata (suelo neutro solo para vecinos directos) |
| `Clash` | `-999` (excluido) | Familias de género incompatibles |

Sobre $G(x)$ se aplican tres reglas deterministas anti-distorsión:
1. **Democión por mayoría ajena:** si $\text{foreign\_specific\_ratio} > 0.5$ y el artista carece de escudo relacional (sin arista con $A$, sin ListenBrainz y $C(x) < 7$), entonces $G(x) \leftarrow \min(G(x), 42)$ y queda marcado como `foreign_demoted`.
2. **Techo sin vínculo probado:** si el artista fue validado como `~Ax`, no aparece en ListenBrainz y tiene consenso $C(x) = 0$, entonces $G(x) \leftarrow \min(G(x), 72)$. Una etiqueta de género aislada nunca supera a un vecino anclado a la semilla.
3. **Promoción dual («2 de 3»):** si $x$ es `Compatible` o `Secondary` con $G(x) < 88$ y posee `A<->` o al menos 2 de 3 evidencias independientes (`vínculo con A`, `ListenBrainz`, `C(x) >= 9`), asciende a $G(x) = 88$ (nunca aplicable a `Clash` ni a `Unknown` sin ancla).

### 4.2 Escala logarítmica suave de audiencia $A(x)$ y corrección por hit viral único

$$A(x) = \operatorname{round}\!\left(12 \cdot \operatorname{clamp}\!\left(\log_{10}(\text{aud}(x)) - 4.0,\; 0.0,\; 4.2\right)\right) \in [0, 50]$$

Esta curva es **estrictamente monótona** (`50k -> 8`, `1.2M -> 25`, `13.5M -> 38`, `>= 160M -> 50`): mantiene a los referentes consolidados por encima de artistas diminutos sin permitir que una superestrella con 150M de oyentes aplaste por sí sola la afinidad estilística.

**Corrección de audiencia por éxito viral único (`correct_viral_audience`):** cuando un artista tiene mayor audiencia mensual que la semilla ($\text{aud}(x) > \text{aud}(A)$) impulsada por un único mega-hit atípico, se escala en **la misma unidad** (sin mezclar nunca reproducciones acumuladas con oyentes mensuales) utilizando la dominancia interna de su Top 5:

$$\text{dom} = \frac{\text{top}_1}{\sum_{k=1}^{5} \text{top}_k}, \qquad t = \operatorname{clamp}\!\left(\frac{\text{dom} - 0.50}{0.20},\; 0,\; 1\right)$$

$$\text{factor} = 1 - t \cdot \left(1 - \operatorname{clamp}\!\left(\frac{\operatorname{median}(\text{top}_{2..5})}{\text{top}_1},\; 0.25,\; 1.0\right)\right), \qquad \text{aud}'(x) = \operatorname{round}(\text{aud}(x) \cdot \text{factor})$$

Adicionalmente, la **guarda contra mega-hubs (`is_hub_outlier`)** rechaza candidatos solo-ListenBrainz con $\text{aud}(x) > 3 \cdot \text{aud}(A)$ (para $\text{aud}(A) \ge 100\,000$) cuando no cumplen un encaje fuerte con los géneros propios de la semilla.

### 4.3 Consenso ponderado con rendimientos decrecientes $C(x)$

Para impedir cámaras de eco creadas por racimos marginales, cada voto de recomendación desde un par $u$ se pondera por su propia calidad estilística y anclaje al grafo (`recommender_vote_weight`):

$$w_{\text{voto}}(u) = w_{\text{estilo}}(u) \cdot m_{\text{grafo}}(u)$$

donde $w_{\text{estilo}} \in \{1.0,\; 0.90,\; 0.55,\; 0.25,\; 0.10\}$ y $m_{\text{grafo}} \in \{1.25\text{ para }A\!\leftrightarrow\!u,\; 1.10\text{ para }A\!\to\!u\text{ o }u\!\to\!A,\; 1.0\}$. El peso agregado $W_{\text{cons}}$ se comprime logarítmicamente:

$$C(x) = \operatorname{clamp}\!\left(\operatorname{round}\!\left(12 \cdot \frac{\ln(1 + W_{\text{cons}})}{\ln 6}\right),\; 0,\; 12\right)$$

### 4.4 Vínculo con semilla con techo compartido $S(x)$

$$S(x) = \min\!\left(30,\; S_{\text{graph}}(x) + S_{\text{global\_inter}}(x) + S_{\text{LB}}(x) + B_{\text{cross}}(x)\right)$$

El techo compartido de `30` puntos evita la doble contabilización cuando varias fuentes coinciden en el mismo artista, mientras premia moderadamente la confirmación cruzada ($B_{\text{cross}} = +4$).

---

## 5. Selección Suave de Radio y Curación de Pistas

### 5.1 Compuerta intrínseca de elegibilidad y muestreo exponencial continuo

Antes de asignar probabilidades de reproducción, `is_radio_eligible_artist` aplica un filtro binario intrínseco: excluye `foreign_demoted`, `Clash`, `Compatible` sin ancla y `Unknown` sin ancla, asignándoles probabilidad exactamente $0$ sin distorsionar las colas pequeñas.

Sobre los $N$ artistas elegibles ordenados por el ranker agnóstico ($i = 0, 1, \dots, N-1$), se sustituyen los saltos bruscos entre cubos fijos (60/30/10) por una **distribución exponencial suave con ventana deslizante de 30 pistas** (`smooth_rank_weight`):

$$w(i) = \frac{\exp\!\left(-\dfrac{i}{\max(8.0,\; 0.30 \cdot N)}\right)}{1 + 0.5 \cdot \text{played\_last\_30}(i)}$$

* Para $N = 50$, esta ley continua reproduce de forma natural un equilibrio aproximado de **~57 % pilares Top 12 / ~33 % zona media / ~10 % descubrimientos de cola**, eliminando los precipicios artificiales entre posiciones adyacentes (`#12` vs. `#13`).
* El suelo $\tau \ge 8.0$ evita la sobreconcentración cuando el pool es reducido ($N \approx 15$).
* El **enfriamiento adaptativo** evita repeticiones inmediatas sin agotar pools pequeños:

$$\text{cooldown}(N) = \min\!\left(5,\; \left\lfloor \frac{N}{3} \right\rfloor\right)$$

### 5.2 Selección de pista limpia y democión de colaboraciones externas

Una vez elegido el artista, `pick_weighted_fresh_song_filtered` selecciona entre sus 5 mejores canciones no reproducidas con pesos decrecientes suaves $[5, 4, 3, 2, 1]$ (usando un PRNG determinista `xorshift64*` sin dependencias externas), aplicando dos filtros de higiene sonora sobre todo el catálogo cargado (hasta 45 temas):

1. **Democión de versiones alternativas (`has_alt_version_marker`):** pospone versiones en directo, acústicas, karaoke, *sped up*, *slowed*, remixes de club y entrevistas (desactivado automáticamente si la propia semilla es una versión alternativa), respetando una lista blanca de sufijos de estudio limpios (*Remastered*, *Radio Edit*, *Album Version*).
2. **Democión de colaboraciones fuera de escena:** si una pista acredita a un co-artista ausente del pool activo de la estación, se desplaza por detrás de los temas limpios del artista siempre que existan $\ge 3$ canciones limpias (por ejemplo, evitando que una colaboración puntual de reguetón rompa una estación de balada), preservando intactos los duetos entre artistas que sí pertenecen al pool.

### 5.3 Recolección acotada y persistencia local determinista

El recolector en segundo plano detiene la exploración de forma acotada (`decide_collector_close`) al alcanzar el primero de tres límites: 70 candidatos verificados (recortados a un pool final de 50 con tope de 10 candidatos solo-ListenBrainz), 25 segundos de presupuesto total o agotamiento de fronteras (máximo 64 artistas sondeados o 3 oleadas vacías). El pool final se persiste atómicamente en `data/discover_pool.json` (versionado con `ALGO_VERSION`, TTL de 7 días, tope de 2 MB y protección contra enlaces simbólicos), permitiendo reanudar la estación en `0 ms` al reabrir AmpEar.

---

## 6. Compromisos de diseño (*Trade-offs*) y limitaciones conocidas

Una especificación técnica honesta debe declarar dónde están los límites del enfoque:

* **Dependencia de metadatos abiertos en artistas muy emergentes:** si un artista local o recién debutado no existe en Wikidata ni en MusicBrainz y carece de suficientes vecinos públicos, el motor cae con elegancia al modo degradado (solo vecinos directos de catálogo + filtro de texto), sacrificando profundidad de pool para no inventar similitudes falsas.
* **Sin personalización a largo plazo por diseño:** al operar bajo una política estricta *Zero-Account / Zero-Profiling*, dos usuarios que inicien una estación desde la misma semilla obtendrán la misma distribución de escena (variando únicamente el muestreo probabilístico y las etiquetas manuales `+ tag` añadidas en la sesión).
* **Sensibilidad a ruido regional en listas de vecinos:** las plataformas públicas rotan ocasionalmente sus listas de «artistas relacionados» según región; el reintento acotado cross-región (`retry_alternate_region_once`) mitiga falsos negativos sin garantizar cobertura total del 100 % del catálogo mundial.
* **Coste de arranque en frío vs. caché:** el arranque rápido entrega las primeras pistas en ~1–5 s mientras las oleadas del grafo completan el pool de 50 artistas en segundo plano (~15–20 s), amortizado después a `0 ms` mediante caché en memoria (45 min) y persistencia en disco (7 días).

---

## 7. Verificación reproducible (trazabilidad con el código)

Cada propiedad descrita en este documento está cubierta por tests unitarios deterministas y offline ejecutables con `cd src-tauri && cargo test`:

| Propiedad / Mecanismo | Módulo | Test de verificación |
| :--- | :--- | :--- |
| Las 7 invariantes de `SeedAnchoredGraph` | [`seed_graph.rs`](src-tauri/src/seed_graph.rs) | `enforces_all_seven_seed_anchored_graph_properties` |
| Separación `own` vs. `neighborhood`, compuerta LB y colas `T1..T5` | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `enforces_own_vs_neighborhood_lb_gate_graph_promotion_queue_tiers_and_deadlines` |
| Escala suave de audiencia y ranker agnóstico (*depth-free*) | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `smooth_audience_and_agnostic_ranker_are_honest_and_depth_free` |
| Jerarquía de estilos y rechazo de choques (`Clash`) | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `evaluates_artist_style_hierarchy_and_rejects_clashes` |
| Muestreo suave, *cooldown* adaptativo y rotación Top 5 | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `weighted_tier_selector_balances_60_30_10_respects_cooldown_and_rotates_top5_hits` |
| Democión de colaboraciones externas y versiones alternativas | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `parses_co_artists_and_demotes_external_collabs_and_alt_versions` |
| Matriz de consenso multi-fuente y anti-dilución | [`discover_ranker.rs`](src-tauri/src/discover_ranker.rs) | `multi_source_consensus_matrix_surfaces_balada_and_pop_latino_over_single_source_rock` |
| Taxonomía canónica y bloqueo de ruido SEO | [`discover_ranker.rs`](src-tauri/src/discover_ranker.rs) | `canonical_taxonomy_blocks_labels_acronyms_and_artists_while_keeping_real_genres` |
| Persistencia de pool con versión de algoritmo | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `persisted_discover_pool_round_trip_preserves_artist_metadata` |

---

## Cómo citar este trabajo

Si utilizas este diseño, sus invariantes de grafo o su implementación como referencia en un proyecto, artículo o estudio, puedes citar el repositorio mediante [`CITATION.cff`](CITATION.cff) (botón **"Cite this repository"** en GitHub):

```bibtex
@software{cabrera_ampear_2026,
  author  = {Cabrera, Jose (AmaruDev)},
  title   = {AmpEar: Zero-Account Seed-Anchored Music Discovery Engine and Retro Desktop Audio Player},
  year    = {2026},
  version = {1.0.0},
  url     = {https://github.com/Josewcab/AmpEar},
  license = {GPL-3.0-or-later}
}
```
