// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::{BasePhysicalPlan, PhysicalSchemaProducer};
use base::{ContextRef, PhysicalPlan, Plan};

pub struct PhysicalCalcFoundRows {
    pub PhysicalSchemaProducer: PhysicalSchemaProducer,
}

pub fn NewPhysicalCalcFoundRows(
    ctx: ContextRef,
    data: Box<dyn PhysicalPlan>,
    count: Box<dyn PhysicalPlan>,
) -> Box<dyn PhysicalPlan> {
    let mut base =
        BasePhysicalPlan::New(ctx, plancodec::TypeCalcFoundRows, data.query_block_offset());
    base.set_stats(data.stats_info().clone());
    base.set_output_names(data.output_names());
    base.SetChildrenReqProps(vec![Box::default(), Box::default()]);
    let mut producer = PhysicalSchemaProducer::New(base);
    producer.SetSchema(data.schema().Clone());
    producer.BasePhysicalPlan.SetChildren(vec![data, count]);
    Box::new(PhysicalCalcFoundRows {
        PhysicalSchemaProducer: producer,
    })
}

impl PhysicalCalcFoundRows {
    pub fn Clone(&self, new_ctx: ContextRef) -> Result<Self, expression::Error> {
        let mut producer = PhysicalSchemaProducer::New(
            self.PhysicalSchemaProducer
                .BasePhysicalPlan
                .CloneWithNewCtx(new_ctx)?,
        );
        if let Some(schema) = self.PhysicalSchemaProducer.SchemaRef() {
            producer.SetSchema(schema.Clone());
        }
        Ok(Self {
            PhysicalSchemaProducer: producer,
        })
    }

    /// 估算内存占用（委托 Schema 生产者）。
    pub fn MemoryUsage(&self) -> i64 {
        self.PhysicalSchemaProducer.MemoryUsage()
    }

    /// EXPLAIN 无额外字段，返回空串。
    pub fn ExplainInfo(&self) -> String {
        String::new()
    }
}
