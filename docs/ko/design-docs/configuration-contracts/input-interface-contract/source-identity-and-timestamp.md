# 소스 식별 및 타임스탬프 요구사항

> **관련:** FR-VEL-006 (소스 식별 메타데이터), FR-VEL-007 (관찰 시간 메타데이터), FR-VEL-008 (상관 메타데이터), STKH-VEL-006, STKH-VEL-007, STKH-VEL-008
> **참조 예시:** [`vendor-a-npu-status-v1.2.0.yaml`](../../../../../interfaces/vendor-a-npu-evidence-layer-package/schemas/vendor-a-npu-status-v1.2.0.yaml)

## 1. 목적

이 문서는 소스 레코드가 자신을 식별하는 방법(소스 식별)과 관찰 시간을 표현하는 방법(타임스탬프)을 정의합니다. 이러한 필드는 추적성 요구사항(FR-VEL-006, FR-VEL-007)의 전제 조건이며 Traceability Enricher에 의해 정규화된 Vehicle Evidence로 전파됩니다.

## 2. 설계 위치

VEL 아키텍처에서 식별 및 타임스탬프 필드는 입력 인터페이스 정의에 소스별로 선언됩니다. 이는 모든 소스가 제공해야 하는 공통 필수 필드이며 다운스트림 추적성 및 상관을 가능하게 합니다. 이 문서는 데이터 표현 및 구성 형식만 지정합니다.

## 3. 소스 데이터 모델

### 3.1 소스 식별 필드

각 입력 인터페이스 정의는 다음 식별 필드를 반드시 선언해야 합니다:

| 필드 | 설명 | 필수 여부 | 참고 |
| --- | --- | --- | --- |
| `source_id` | 레코드를 생성한 소스(벤더/하드웨어/OS/S-CORE 모듈) 식별. | required | 정규화 출력에서 `identity.sourceId`로 사용. |
| `workload_id` | 레코드가 속한 워크로드 또는 실행 컨텍스트 식별. | required | `identity.workloadId`로 사용. |
| `resource_id` | 관찰 중인 특정 리소스(예: NPU-0, CPU-2) 식별. | required | `identity.resourceId`로 사용. |
| `execution_id` | 실행 인스턴스 식별. 상관 식별자 역할도 함. | required | `identity.executionInstanceId` 및 `identity.correlationId`로 사용. |
| `message_id` | 원시 메시지 자체의 고유 식별자. | required | `traceability.sourceMessageId`로 사용. execution_id와 구별됨; 여러 메시지가 동일한 execution_id를 공유할 수 있음. |

### 3.2 타임스탬프 요구사항

입력 인터페이스 정의는 타임스탬프 필드를 반드시 선언해야 합니다. 요구사항:

- **필드 이름 규칙:** `timestamp_ns` (클록 도메인에 따라 epoch 이후 또는 부팅 이후의 나노초).
- **유형:** `uint64` (나노초, 음수가 아님).
- **필수 여부:** `required: true`.
- **클록 도메인:** 입력 인터페이스 정의에서 선언하지 않습니다. 원시 스키마는 값만 전달하며, 클록 도메인(`monotonic`: 부팅 이후, `wall-clock`: epoch)은 소스별로 정규화 매핑에서 선언합니다(`defaults.time.clockDomain` 및 `timestamp` 변환, Section 4.2 참조). 기본값은 런타임/하드웨어 메트릭의 경우 `monotonic`(vendor-a 매핑), S-CORE 모듈의 경우 `wall-clock`입니다. 이를 통해 혼합 도메인 소스가 한 배포에서 공존할 수 있습니다. 수집기는 `observationClock`(Section 4.3)이 주어진 경우에만 도메인을 알게 되며, 이는 관측 시간 기준으로 수집을 제한할 때만 필요합니다.
- **정밀도:** 나노초. 소스가 더 거친 타임스탬프를 제공하는 경우 정규화기가 변환 작업을 사용하여 나노초로 변환해야 합니다.
- **수집기 시간 전략:** 두 가지 시간이 있으며 서로 섞지 않습니다. *관측 시간*은 소스 또는 소스의 필드 바인딩이 `timestamp_ns`로 제공하는 타임스탬프입니다. 이 값이 무엇을 뜻하는지는 수집기가 아니라 소스가 정의합니다. 이벤트가 발생한 시간일 수도 있고(소스 API가 제공하는 경우), 소스나 플러그인이 콜백을 처리했거나 현재 상태를 읽은 시간일 수도 있습니다(예를 들어 Lifecycle 플러그인은 `ILmControl`이 활성화 타임스탬프를 제공하지 않으므로 콜백 또는 시작 시점 조회를 처리한 시간을 기록합니다). 수집기는 이 값을 소스의 자체 클록 도메인 그대로 전달하며 수정하거나 임의로 생성하지 않습니다(창과 비교하기 위한 변환 결과는 별도의 임시 값이며 레코드에 저장되지 않습니다). 필수 `timestamp_ns`가 없으면 `missingRequiredField` 위반입니다. *수집 시간*은 수집기가 레코드를 가져온 시점의 wall-clock 시간(UTC, `CLOCK_REALTIME`)입니다(`RawStateRecord.timestamp`). `monotonic` 값은 wall-clock 창과 직접 비교할 수 없으므로 `collection_window`가 제한하는 대상은 `basis`로 선택합니다.
  - `basis: collection`(기본값)은 수집 시간을 비교합니다. 소스의 클록 도메인과 관계없이 모든 소스에서 동일하게 동작하며 클록에 대한 지식이 필요하지 않지만, 처리 시간 기준으로 수집을 제한합니다. 창 안의 관측 시간을 가졌지만 창이 끝난 뒤 수집된 레코드는 제외됩니다.
  - `basis: observation`은 관측 시간, 즉 소스가 `timestamp_ns`로 제공하는 타임스탬프를 비교합니다. 수집기는 소스가 선언한 `observationClock`(Section 4.3)으로 이를 wall-clock 시간으로 변환하여 비교합니다. 변환은 값을 wall-clock 시간으로 표현할 뿐이며 타임스탬프가 무엇을 뜻하는지를 바꾸지 않고 정확도를 높이지도 않습니다. 따라서 콜백을 처리한 시간을 기록하는 소스는 그 시간을 기준으로 필터링됩니다. 변환 결과는 비교에만 사용되며 레코드의 `timestamp_ns`는 변경되지 않습니다. 관측 시간이 창 안에 있으면 늦게 수집된 레코드도 유지되고, 창 안에서 수집되었더라도 관측 시간이 창 이전인 레코드는 제외됩니다. 수집 주기 기준으로 미래인 관측 시간은 제공된 값 그대로 미래에 배치됩니다. 수집기는 값을 보정하지 않고 타당성도 판단하지 않으므로, 창이 그 시점까지 이어지는 경우에만 유지됩니다.
  - `observationClock`을 선언하지 않은 수집기는 소스 클록과 wall-clock 시간 사이의 신뢰할 수 있는 관계를 알 수 없습니다. 이 경우 소스를 읽기 전에 관측 시간 기준 창을 `CONFIGURATION_ERROR`로 거부하며 추측하지 않습니다. 이 거부는 장애가 아닙니다. 이벤트는 소비되지 않고, 수집기 상태는 바뀌지 않으며, 오류로 집계되지 않습니다. 창을 변경하거나 제거하거나 클록을 선언할 때까지 모든 수집 호출이 같은 방식으로 거부됩니다.
  - 관측 시간 기준 창에 배치할 수 없는 레코드(`timestamp_ns` 없음, 부호 없는 정수가 아닌 값, 표현할 수 없는 시간)는 제외되며, 사유별·수집 주기별로 `WARNING` 진단 1건이 `errorCategory: SCHEMA_VIOLATION`과 `failureCategory`(`missingRequiredField`, `invalidType` 또는 `outOfRange`)로 보고됩니다. 진단 메시지에는 제외된 레코드 수가 포함됩니다.
  - 창 밖의 레코드와 배치할 수 없는 레코드는 폐기됩니다. 이후 수집 주기로 보관되지 않으며 다시 전달되지도 않습니다. 소멸성으로 읽는 소스(이벤트 큐)에서는 제외된 이벤트가 이미 소비된 것입니다. 소스를 읽지 않은 채로 두는 경우는 위의 거부뿐입니다.
  - 두 경계는 어느 `basis`에서나 경계값을 포함합니다(`start <= t <= end`). 경계를 공유하는 인접한 두 창은 정확히 그 시점의 이벤트를 모두 포함하므로, 겹치지 않는 창이 필요하면 끝을 다음 시작보다 1나노초 앞에 둡니다.

### 3.3 계약에서의 식별/타임스탬프 배치

식별 및 타임스탬프 필드는 입력 인터페이스 정의의 `spec.fields` 목록의 일부입니다. 선언된 `name`으로 구별할 수 있으며 다운스트림 컴포넌트는 이름으로 참조합니다.

### 3.4 고유성 및 상관 의미론

- 각 원시 메시지는 정확한 출처를 허용하도록 고유한 `message_id`를 가져야 합니다. 소스가 제공한 `message_id`는 변경 없이 유지되므로, `message_id`를 제공하는 소스가 그 고유성을 책임집니다. 소스가 `message_id`를 제공하지 않으면 VEL이 합성 메시지 ID를 생성하며, 따라서 `message_id`의 누락은 스키마 위반이 아닙니다.
- 합성 메시지 ID는 레코드 내용이 아니라 수집된 이벤트를 식별합니다. 값이 동일한 두 이벤트도 서로 다른 ID를 가집니다. 이 ID는 수집기 ID, 수집기 인스턴스의 시작 시각, 인스턴스별 일련번호(`vel.synthetic.<collector_id>.<instance>.<sequence>`)로 구성되므로 수집기를 재시작한 뒤에도 ID가 반복되지 않습니다. 재시작 후 다시 전달된 소스 이벤트는 새로운 이벤트로 취급되어 새 ID를 받으며, 합성 ID는 재전달을 중복 제거하지 않습니다.
- 소스가 제공한 `message_id`가 비어 있거나 공백뿐이면 누락된 것으로 보고 합성 ID로 대체합니다. 사용할 수 있는 ID가 전혀 없으면 `message_id`에 대한 `missingRequiredField` 위반으로 레코드를 거부합니다.
- `execution_id`는 항상 상관 식별자입니다 (FR-VEL-008). 여러 메시지에서 공유될 수 있으며(예: 한 추론 실행의 모든 메시지), 다운스트림 소비자가 동일한 소스 이벤트에 속한 evidence 레코드를 그룹화할 수 있습니다. 별도의 상관 필드는 필요하지 않습니다.
- VEL은 소스 간 클록 동기화를 보장하지 않습니다; 각 소스의 정규화 매핑이 자체 클록 도메인을 선언하며 소비자는 여러 소스의 레코드를 집계할 때 도메인 차이를 고려해야 합니다.

## 4. 구성 형식

### 4.1 입력 인터페이스 정의의 식별 및 타임스탬프 필드

```yaml
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata:
  name: vendor-a-npu-status
  version: 1.2.0
spec:
  owner: runtime-vendor
  encoding: json
  messageType: VendorANpuStatus
  additionalFields: reject
  fields:
    - {name: message_id, path: $.message_id, type: string, required: true}
    - {name: source_id, path: $.source_id, type: string, required: true}
    - {name: workload_id, path: $.workload_id, type: string, required: true}
    - {name: execution_id, path: $.execution_id, type: string, required: true}
    - {name: resource_id, path: $.resource_id, type: string, required: true}
    - {name: timestamp_ns, path: $.timestamp_ns, type: uint64, required: true}
    # ... 간결성을 위해 추가 소스별 필드 생략
```

### 4.2 클록 도메인 선언 (정규화 매핑)

클록 도메인은 정규화 출력의 속성이므로(출력 스키마가 `time.clockDomain`을 필수로 요구함) 입력 인터페이스 정의가 아니라 정규화 매핑에서 선언합니다. 수집기는 `timestamp_ns`를 변경 없이 전달하며 도메인을 알 필요가 없습니다(관측 시간 기준으로 수집을 제한하는 경우 제외, Section 4.3). 도메인은 이후 정규화 단계에서 부여됩니다.

```yaml
spec:
  defaults:
    time: {clockDomain: monotonic}   # 또는 wall-clock
  commonMappings:
    - sourcePath: $.timestamp_ns
      targetPath: $.time.eventTimestampNs
      required: true
      transform: {operation: timestamp, sourceUnit: ns, clockDomain: monotonic}
```

배포는 특정 소스의 `EvidenceNormalizationRule`에서 기본값을 재정의할 수 있습니다(예: 정상 클록 하드웨어 소스에 `monotonic`). 원시 스키마에 별도의 `time` 블록은 필요하지 않습니다.

### 4.3 관측 클록 (수집기 구성)

관측 시간 기준으로 수집을 제한하려면 수집기가 소스의 `timestamp_ns`가 어떤 클록의 값이며 wall-clock 시간과 어떤 관계인지 알아야 합니다. 이 관계는 배포가 선언하는 것이며 소스에서 측정하지 않습니다. 이는 입력 인터페이스 정의가 아니라 소스의 `VehicleEvidenceCollector`(`spec.observationClock`, [소스 수집기 인터페이스 설계](../../evidence-ingestion/source-collector-interface-design.md#6-공통-수집기-구성) 참조)에서 선언합니다.

```yaml
spec:
  observationClock: {domain: wall-clock}                         # timestamp_ns는 Unix epoch 기준
  # observationClock: {domain: monotonic, relation: host}        # 수집기 호스트의 CLOCK_MONOTONIC
  # observationClock: {domain: monotonic, epochOffsetNs: 1700000000000000000}  # 클록이 0이었던 시점의 epoch 시간 (고정 값)
```

- **의도된 보장 범위.** `observationClock`은 소스의 타임스탬프를 wall-clock 시간과 어떻게 비교할지를 선언합니다. 소스 클록과 wall-clock이 동기화되어 있다는 것, 또는 선언한 관계가 계속 정확하다는 것을 보장하지 않습니다. 수집기는 wall-clock 조정, 호스트 일시 중단, 오래된 `epochOffsetNs`, 도메인 불일치를 감지하거나 보고하지 않습니다(아래 항목 참조). 따라서 관측 시간 기준 창의 결과는 소스가 제공하는 타임스탬프와 배포가 선언한 관계만큼만 정확하며, 레코드의 관측 시간과 수집 사이에 이런 변화가 있으면 레코드가 잘못 포함되거나 제외될 수 있습니다. 이러한 한계를 받아들이고 문서화하는 것이 첫 구현의 의도된 범위입니다. 감지는 의도적으로 포함하지 않습니다. 허용 오차 값(새로운 설정)이 필요하고, 오래된 고정 오프셋은 전혀 알아낼 수 없기 때문입니다. 이 한계를 받아들일 수 없는 배포는 클록 관계가 필요 없는 `basis: collection`을 사용합니다.
- **도메인.** `domain`은 정규화 매핑의 `clockDomain`과 같은 이름을 사용하며 같은 소스의 `clockDomain`과 같아야 합니다. 수집기는 수집이 정규화에 의존하지 않도록 매핑을 읽지 않으므로 불일치를 감지할 수 없으며, 불일치하면 오류 없이 잘못된 시점끼리 비교됩니다. 두 선언을 모두 아는 Evidence Runtime은 둘을 등록할 때 `observationClock.domain`과 같은 소스의 `clockDomain`을 비교하여 차이를 구성 오류로 보고해야 합니다(SHOULD). 이 검사가 갖춰질 때까지 둘을 일치시키는 것은 배포 책임입니다.
- **클록.** `wall-clock`은 UTC 기준 Unix epoch입니다(`CLOCK_REALTIME`). `relation: host`인 `monotonic`은 수집기가 실행되는 호스트의 POSIX `CLOCK_MONOTONIC`이며, Linux에서는 시스템이 일시 중단된 시간을 세지 않습니다. 다른 클록(`CLOCK_BOOTTIME`, `CLOCK_MONOTONIC_RAW`, 하드웨어 카운터)을 읽는 소스는 `relation: host`에 해당하지 않으며 `epochOffsetNs`가 필요하고, 그렇지 않으면 관측 시간 기준 창에 사용할 수 없습니다.
- **관계.** `monotonic`은 그 자체로 wall-clock 시간과 관계가 없으므로 관계를 지정해야 합니다. `relation: host`(소스와 수집기가 같은 `CLOCK_MONOTONIC`을 읽음) 또는 명시적 `epochOffsetNs`(소스 클록이 0이었던 시점의 epoch ns)를 사용합니다. 둘 다 지정하지 않거나, 둘 다 지정하거나, 알 수 없는 도메인을 지정하면 수집기 구성을 로드할 때 구성 오류입니다.
- **`epochOffsetNs`의 한계.** 수집기 구성의 고정 값 하나이므로 소스의 클록이 영점을 유지하는 동안에만 올바릅니다. 소스가 재시작할 때 0부터 다시 시작하는 클록(예: 프로세스의 steady 클록)은 재시작할 때마다 새로운 영점을 가지며, 그 이후에는 고정 값이 오류 없이 모든 이벤트를 잘못 배치합니다. 수집기는 소스 재시작을 추적하지 않습니다. 값은 구성을 작성하는 통합 담당자가 책임지며, 클록 영점이 배포 수명 동안 고정된 소스에만 `epochOffsetNs`를 사용하고 그 외 소스는 `wall-clock` 또는 `relation: host`를 선언합니다.
- **`relation: host`의 정확도.** 수집기는 수집 주기마다 한 번 wall-clock과 `CLOCK_MONOTONIC`을 (원자적이지 않게) 차례로 읽고 이벤트를 `sample.wall + (timestamp_ns - sample.monotonic)` 시점으로 배치합니다. 이벤트와 샘플 사이에 두 클록의 차이가 변하지 않았다면, 배치는 두 번 읽는 사이의 시간(일반적으로 마이크로초) 이내로 정확합니다. 차이는 wall-clock이 조정될 때(NTP 단계 조정 또는 수동 변경)와 호스트가 일시 중단될 때(monotonic 클록은 멈추고 wall-clock은 계속 진행) 변합니다. NTP의 속도 조정은 두 클록에 같은 영향을 주므로 이런 방식으로 차이를 바꾸지 않습니다. 조정이나 일시 중단 이전의 레코드가 그 이후에 수집되면 조정 크기 또는 중단된 시간만큼 어긋나게 배치되고, 그 이후의 레코드는 매 주기 다시 샘플링하므로 올바르게 배치됩니다. 이 정확도는 변환에 대한 것일 뿐, 소스가 타임스탬프를 언제 기록했는지에 대해서는 아무것도 말해 주지 않습니다. 이것이 관계가 없는 `monotonic` 소스를 근사하지 않고 거부하는 이유입니다.
- `observationClock`이 없는 수집기는 창이 수집 시간 기준인 한 영향을 받지 않습니다.

## 5. 동작 의미론

- 필수 식별 또는 타임스탬프 필드가 누락된 레코드는 스키마 무효이며 검증 실패 처리 정책에 따라 처리되어야 합니다.
- 식별 값은 Traceability Enricher에 의해 `identity` 및 `traceability` 섹션의 정규화 출력에 복사됩니다.
- 타임스탬프는 정규화된 Vehicle Evidence 레코드에서 클록 도메인과 함께 `time.eventTimestampNs`로 `time.clockDomain`으로 전파됩니다.

## 6. 추적성

| 항목 | 참조 |
| --- | --- |
| 요구사항 | FR-VEL-006, FR-VEL-007, FR-VEL-008, STKH-VEL-006, STKH-VEL-007, STKH-VEL-008 |
| 참조 예시 | [`vendor-a-npu-status-v1.2.0.yaml`](../../../../../interfaces/vendor-a-npu-evidence-layer-package/schemas/vendor-a-npu-status-v1.2.0.yaml) |