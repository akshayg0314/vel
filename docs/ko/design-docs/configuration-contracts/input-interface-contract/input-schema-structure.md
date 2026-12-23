# 입력 스키마 구조 및 필수 필드

> **관련:** FR-VEL-013 (입력 인터페이스 구성), STKH-VEL-013
> **참조 예시:** [`vendor-a-npu-status-v1.2.0.yaml`](../../../../../interfaces/vendor-a-npu-evidence-layer-package/schemas/vendor-a-npu-status-v1.2.0.yaml) — Vendor A NPU 런타임 상태의 표준 입력 인터페이스 정의.

## 1. 목적

이 문서는 **입력 인터페이스 정의** 구성 아티팩트를 정의합니다: VEL이 특정 소스에서 수락하는 원시 소스 데이터의 구조와 필수 필드. 수집기, 검증, 정규화, 품질, 지속성과 같은 모든 다운스트림 컴포넌트가 입력 스키마 형태를 알아야 하므로 Evidence Layer 입력 측의 기반 계약입니다.

## 2. 설계 위치

VEL 아키텍처에서 입력 계약은 구성 기반입니다. 각 소스(런타임 벤더, 하드웨어 장치, S-CORE 모듈)는 자체 입력 인터페이스 정의를 제공합니다. 플랫폼별 수집기는 공통 Evidence Layer와 분리됩니다 (FR-VEL-012). 이 문서는 데이터 표현 및 구성 형식만 지정하며 수집기 구현, 전송 동작 또는 파이프라인 처리는 정의하지 않습니다.

## 3. 소스 데이터 모델

### 3.1 입력 인터페이스 정의는 구성 아티팩트

입력 인터페이스는 하드코딩이 아닌 구성으로 정의됩니다. 각 소스는 자체 입력 인터페이스 정의를 제공하며, 이를 통해 공통 Evidence Layer를 수정하지 않고 새 소스를 추가할 수 있습니다 (FR-VEL-013).

### 3.2 표준 계약 종류: RawEvidenceSchema

입력 계약은 참조 예시 패키지를 미러링하는 `RawEvidenceSchema` 종류를 사용합니다.

### 3.3 계약 구조

각 입력 인터페이스 정의는 다음을 가집니다:

- **메타데이터** — 이름, 버전, 소유자.
- **인코딩** — 원시 소스 레코드의 직렬화 형식. `json`이 표준 인코딩입니다; 다른 인코딩(protobuf, CBOR)은 향후 확장입니다.
- **메시지 유형** — 소스 레코드의 논리적 메시지 유형 이름.
- **필드 목록** — 각 필드는 다음을 가집니다:
  - `name` — 구성 참조에 사용되는 논리적 필드 이름.
  - `path` — 원시 레코드의 필드에 대한 JSONPath (RFC 9535).
  - `type` — 데이터 유형 (string, number, int32, uint64, bool, enum 등).
  - `required` — 필드가 반드시 존재해야 하는지 여부.
  - 선택적 제약 조건: `range`, `allowedValues`, `pattern`, `minimum`, `maximum`.
  - 선택적 `conversion` — [source-collector-interface-design.md Section 3.7](../../evidence-ingestion/source-collector-interface-design.md#37-필드-값-변환-공통-수집기-내부-구조) 참조. raw 값이 인터페이스별, 잠재적으로 개방형 값 집합(예: 향후 소스 릴리스에서 늘어날 수 있는 네이티브 enum)에서 비롯된 필드에 사용됩니다: 현재 알려진 raw 라벨에서 evidence 문자열 형태로의 `values` 맵과, 아직 그 맵에 없는 값에 대한 `unmappedValue`(기본값 `"unknown"`)를 선언합니다 — 인식되지 않은 raw 값은 거부되거나 그대로 보존되지 않고 해당 표준 문자열로 표시됩니다. 수집기는 이런 필드의 이름을 `RawStateRecord.unmapped_fields`에 기록하므로, 정규화는 해당 필드로 만든 evidence에 매핑 기본값 `exact` 대신 `mappingQuality: unmapped`를 보고합니다. 레코드의 값은 각 필드의 스키마 `path`(예: `$.details.pid`, `RawStateRecord::value_at`로 조회)로 접근하며 중첩 객체를 다시 만들 필요가 없습니다. **`conversion`을 사용하는 필드는 `type: enum`/`allowedValues`가 아닌 `type: string`으로 선언됩니다** — 언제 어느 것을 선호할지에 대해서는 아래 Section 3.5를 참조하십시오.
- **추가 필드 정책** — 스키마에 선언되지 않은 필드에 대한 `reject` 또는 `allow`.

입력 계약은 **검증기 중립적**입니다: 계약 형식은 특정 스키마 검증 엔진과 독립적입니다. 구체적인 검증기와 지원되는 제약 조건 유형은 배포 시 선택됩니다.

### 3.4 필수 필드

다운스트림 처리가 이에 의존하므로 다음 필드 범주는 모든 입력 인터페이스 정의에서 **필수**입니다:

| 범주 | 목적 |
| --- | --- |
| `message_id` | 추적성을 위한 원시 소스 메시지의 고유 식별자. |
| `source_id` | 레코드를 생성한 소스 식별. |
| `workload_id` | 워크로드 또는 실행 컨텍스트 식별. |
| `execution_id` | 실행 인스턴스 식별; 상관 식별자로도 사용. |
| `resource_id` | 관찰 중인 특정 하드웨어/소프트웨어 리소스 식별. |
| `timestamp_ns` | 관찰 타임스탬프 (나노초). |

이들은 **공통 필수 필드**입니다. 소스별 필드(예: `inference_latency_us`, `device_state`)는 자체 필수 여부와 함께 추가 필드로 선언됩니다.

### 3.5 필드 유형 분류

입력 계약은 다음 필드 유형을 지원합니다:

| 유형 | 설명 | 예시 |
| --- | --- | --- |
| `string` | UTF-8 텍스트 | `source_id` |
| `uint64` / `uint32` / `uint16` / `uint8` | 부호 없는 정수 | `timestamp_ns`, `device_state` |
| `int64` / `int32` / `int16` / `int8` | 부호 있는 정수 | 부호 있는 메트릭 |
| `number` | 부동 소수점 | ms 단위 지연 시간 |
| `bool` | 참/거짓 | 플래그 |
| `enum` | 제한된 값 집합 | `device_state` 허용 값 |
| `array` | 값 목록 | 다중 값 메트릭 |

수집기의 `ConfigDrivenStateMapper`는 `string`, `enum`, `bool`, `number` 및 위의 정수 유형을 지원합니다. 모든 raw 값은 선언된 유형의 폭에 대해 검사됩니다(예: `300`은 유효한 `uint8`이 아닙니다). 그 외의 유형(예: `array`)을 선언한 스키마는 검증을 검사 없이 통과하지 않고, 수집기를 생성할 때 `CONFIGURATION_ERROR`로 거부됩니다. 유효한 정규식이 아닌 `pattern`과 숫자가 아닌 `minimum`, `maximum`, `range` 한계값도 마찬가지로, 레코드마다 보고되지 않고 생성 시점에 한 번 거부됩니다.

### 3.6 제약 조건

필드는 Schema Validator가 적용할 제약 조건을 선언할 수 있습니다:

- `range: {minimum, maximum}` — 숫자 범위.
- `allowedValues: [..]` — 열거된 값. **`type: enum`/`allowedValues`는 진정으로 폐쇄되고 VEL이 소유/제어하는 값 집합**(예: 고정 구성 선택)에만 예약하십시오. 값 집합이 외부의 인터페이스별 소스(상위 모듈의 네이티브 enum, 오류 코드 테이블 등)에 의해 정의되고 시간이 지나면서 새 멤버를 추가할 수 있는 필드의 경우, 대신 `type: string`과 `conversion` 블록(Section 3.3)을 선호하십시오 — 이렇게 하면 소스가 VEL 구성이 아직 인식하지 못하는 것을 도입하더라도 raw 레코드가 항상 유효하고 거부되지 않는 값을 전달할 수 있습니다.
- `pattern` — 문자열의 정규식 패턴.
- `required: true/false` — 존재 요구 사항.

## 4. 구성 형식

### 4.1 입력 인터페이스 정의 예시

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
    - name: inference_latency_us
      path: $.inference_latency_us
      type: uint32
      required: false
      range: {minimum: 0, maximum: 10000000}
    - name: device_state
      path: $.device_state
      type: uint8
      required: true
      allowedValues: [0, 1, 2, 3]
    - {name: vendor_error_code, path: $.vendor_error_code, type: string, required: false}
```

### 4.2 원시 소스 레코드 예시 (JSON)

```json
{
  "message_id": "msg-0001",
  "source_id": "vendor-a-npu",
  "workload_id": "inference-workload",
  "execution_id": "exec-42",
  "resource_id": "npu-0",
  "timestamp_ns": 1710000000000000000,
  "inference_latency_us": 38400,
  "device_state": 2,
  "vendor_error_code": "0xA17"
}
```

## 5. 동작 의미론

- 소스 레코드는 모든 `required: true` 필드가 존재하고, 존재하는 필드가 선언된 유형과 일치하며, 모든 선언된 제약 조건을 충족할 때 **스키마 유효**입니다.
- `additionalFields` 정책은 선언되지 않은 필드가 거부(`reject`) 또는 허용(`allow`)되는지 결정합니다. 엄격한 계약을 적용하려면 기본 권장 사항은 `reject`입니다.

## 6. 추적성

| 항목 | 참조 |
| --- | --- |
| 요구사항 | FR-VEL-013, STKH-VEL-013 |
| 참조 예시 | [`vendor-a-npu-status-v1.2.0.yaml`](../../../../../interfaces/vendor-a-npu-evidence-layer-package/schemas/vendor-a-npu-status-v1.2.0.yaml) |