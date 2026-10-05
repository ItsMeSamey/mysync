function publicSurface (obj) {
  const methods = new Set()
  const getters = new Set()
  let proto = Object.getPrototypeOf(obj)
  while (proto && proto !== Object.prototype) {
    const ctor = proto.constructor && proto.constructor.name
    if (ctor === 'EventEmitter' || ctor === 'ReadyResource') break
    for (const name of Object.getOwnPropertyNames(proto)) {
      if (name === 'constructor' || name.startsWith('_')) continue
      const descriptor = Object.getOwnPropertyDescriptor(proto, name)
      if (descriptor && typeof descriptor.value === 'function') methods.add(name)
      if (descriptor && typeof descriptor.get === 'function') getters.add(name)
    }
    proto = Object.getPrototypeOf(proto)
  }
  const properties = Object.getOwnPropertyNames(obj)
    .filter(name => !name.startsWith('_'))
    .filter(name => {
      const descriptor = Object.getOwnPropertyDescriptor(obj, name)
      return !descriptor || typeof descriptor.value !== 'function'
    })
    .sort()
  return { methods: [...methods].sort(), getters: [...getters].sort(), properties }
}

function publicStatics (ctor) {
  return Object.getOwnPropertyNames(ctor)
    .filter(name => !['length', 'name', 'prototype', 'arguments', 'caller'].includes(name) && !name.startsWith('_'))
    .sort()
}
publicSurface.statics = publicStatics
module.exports = publicSurface
